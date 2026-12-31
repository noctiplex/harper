use std::iter::once;
use std::panic::AssertUnwindSafe;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};

use crate::rect::Rect;
use crate::windows_broker::diagnostics;
use crate::windows_broker::get_focused_monitor_scale;
use crate::windows_broker::text_range::SpanLocator;
use crate::windows_broker::typing::{type_suggestion, wait_until};
use harper_core::{Span, linting::Suggestion};
use is_macro::Is;
use uiautomation::types::{ControlType, Handle, TreeScope, UIProperty};
use uiautomation::variants::Variant;
use uiautomation::{
    UIAutomation, UIElement,
    core::UICondition,
    patterns::{UITextPattern, UITextRange, UIValuePattern},
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Accessibility::IUIAutomationTextRange;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

const SEARCH_LIMIT: Duration = Duration::from_millis(150);
const SLOW_READ: Duration = Duration::from_millis(300);

/// Information about a worker thread.
struct WorkerData {
    sender: SyncSender<(WorkerJob, Vec<JobArgument>)>,
    receiver: Receiver<JobResult>,
}

#[derive(Debug)]
struct ApplySuggestionRequest {
    window: isize,
    expected_text: String,
    span: Span<char>,
    suggestion: Suggestion,
}

#[derive(Debug, Is)]
enum JobArgument {
    Apply(ApplySuggestionRequest),
    Span(Span<char>),
    Window(isize),
    Text(String),
}

/// The result of a job run by the worker thread.
#[derive(Debug, Is)]
enum JobResult {
    String(String),
    GroupedRects(Vec<Vec<Rect>>),
    Applied,
    Err,
}

/// An actual function pointer to be run by the worker thread.
type WorkerJob = fn(&UIAutomation, Vec<JobArgument>) -> JobResult;

/// A job whose result has not been collected yet.
#[derive(Debug, Clone, Copy)]
enum InFlight {
    Text,
    Rects,
    Apply,
    /// The caller lost interest, for example because the focused window changed. The result is
    /// thrown away when it arrives.
    Discarded,
}

/// Progress of a non-blocking accessibility read.
#[derive(Debug)]
pub enum ReadStep {
    /// No job is running, so a new one may be started.
    Idle,
    /// The worker is still busy; there is nothing to do this frame.
    Pending,
    /// The focused element's text.
    Text(String),
    /// One group of bounding boxes per requested span, in request order.
    Rects(Vec<Vec<Rect>>),
    /// The job failed or produced an unexpected result.
    Failed,
}

/// Runs and communicates with a worker thread to interact with the Win32 Automation API to query the accessibility tree.
/// Necessary because the API has very specific thread setting requirements to work.
///
/// Reads are non-blocking: the caller starts a job with `request_text` or `request_rects` and
/// collects it later with `poll`, so an accessibility provider that answers slowly, as Chromium
/// does while it is busy, never stalls the overlay's event loop.
pub struct AutomationService {
    worker_data: Option<WorkerData>,
    // Needed to redirect focus to the last focused window when the focus arrives on the Harper highlighter window
    last_focused_window: Option<isize>,
    /// The job currently running on the worker, if any.
    in_flight: Option<InFlight>,
    pending_apply: Option<ApplySuggestionRequest>,
}

impl AutomationService {
    pub fn create_and_start() -> Self {
        let mut output = Self {
            last_focused_window: None,
            worker_data: None,
            in_flight: None,
            pending_apply: None,
        };

        output.start_worker_thread();

        output
    }

    /// Starts the worker thread if it is not already running.
    /// Does nothing if the worker thread is already running.
    fn start_worker_thread(&mut self) {
        let (job_sender, job_receiver) = sync_channel::<(WorkerJob, Vec<JobArgument>)>(1);
        let (result_sender, result_receiver) = sync_channel(1);

        std::thread::spawn(move || {
            let automation = UIAutomation::new().unwrap();

            // `recv` sleeps until a job arrives and fails once the service, and with it the
            // sending side of the channel, has been dropped.
            while let Ok((job, arguments)) = job_receiver.recv() {
                let result =
                    std::panic::catch_unwind(AssertUnwindSafe(|| job(&automation, arguments)))
                        .unwrap_or(JobResult::Err);

                // Stop the thread if the other side of the channel has been closed (or dropped).
                if result_sender.send(result).is_err() {
                    break;
                }
            }
        });

        self.worker_data = Some(WorkerData {
            receiver: result_receiver,
            sender: job_sender,
        });
    }

    /// Stops the worker thread if it is running. This method does nothing if it is not running.
    fn stop_worker_thread(&mut self) {
        // This drops the inner fields, which closes the channel, which signals to the worker to stop running.
        self.worker_data = None;
    }

    /// Starts a job without waiting for it. Returns `false` if the worker is missing or busy.
    fn start_job(&mut self, kind: InFlight, job: WorkerJob, arguments: Vec<JobArgument>) -> bool {
        if self.in_flight.is_some() {
            return false;
        }
        let Some(worker_data) = self.worker_data.as_ref() else {
            return false;
        };
        if worker_data.sender.try_send((job, arguments)).is_err() {
            return false;
        }
        self.in_flight = Some(kind);
        true
    }

    /// Starts reading the text of the focused element in the foreground window. Collect the
    /// result with `poll`.
    pub fn request_text(&mut self) -> bool {
        let Some(window) = self.resolve_focused_window() else {
            return false;
        };
        self.start_job(
            InFlight::Text,
            get_text_job,
            vec![JobArgument::Window(window)],
        )
    }

    /// Collects the running job's result if it has finished, without waiting.
    pub fn poll(&mut self) -> ReadStep {
        let Some(kind) = self.in_flight else {
            return if self.start_pending_apply() {
                ReadStep::Pending
            } else {
                ReadStep::Idle
            };
        };
        let Some(worker_data) = self.worker_data.as_ref() else {
            self.in_flight = None;
            return ReadStep::Failed;
        };

        match worker_data.receiver.try_recv() {
            Err(TryRecvError::Empty) => ReadStep::Pending,
            Err(TryRecvError::Disconnected) => {
                self.in_flight = None;
                ReadStep::Failed
            }
            Ok(result) => {
                self.in_flight = None;
                if self.start_pending_apply() {
                    return ReadStep::Pending;
                }
                match (kind, result) {
                    (InFlight::Apply, _) => ReadStep::Idle,
                    (InFlight::Discarded, _) => ReadStep::Idle,
                    (InFlight::Text, JobResult::String(text)) => ReadStep::Text(text),
                    (InFlight::Rects, JobResult::GroupedRects(rects)) => ReadStep::Rects(rects),
                    _ => ReadStep::Failed,
                }
            }
        }
    }

    /// Marks the running job's result as unwanted, for example after the focused window changed.
    pub fn discard_pending(&mut self) {
        if self.in_flight.is_some() && !matches!(self.in_flight, Some(InFlight::Apply)) {
            self.in_flight = Some(InFlight::Discarded);
        }
    }

    pub fn apply_suggestion(
        &mut self,
        expected_text: String,
        span: Span<char>,
        suggestion: Suggestion,
    ) {
        let Some(window) = self.resolve_focused_window() else {
            diagnostics::note_event("apply", "no source window");
            return;
        };
        diagnostics::note(window, "apply", "requested");

        self.pending_apply = Some(ApplySuggestionRequest {
            window,
            expected_text,
            span,
            suggestion,
        });
        self.start_pending_apply();
    }

    fn start_pending_apply(&mut self) -> bool {
        if self.in_flight.is_some() {
            return false;
        }
        let Some(request) = self.pending_apply.take() else {
            return false;
        };
        self.start_job(
            InFlight::Apply,
            apply_suggestion_job,
            vec![JobArgument::Apply(request)],
        )
    }

    /// Starts computing the bounding boxes of `spans` within the focused element holding `text`.
    /// Each span may have multiple bounding boxes, and the result keeps the input order. Collect
    /// the result with `poll`.
    pub fn request_rects(
        &mut self,
        text: &str,
        spans: impl IntoIterator<Item = Span<char>>,
    ) -> bool {
        let Some(window) = self.resolve_focused_window() else {
            return false;
        };
        self.start_job(
            InFlight::Rects,
            get_bounding_rect_job,
            once(JobArgument::Window(window))
                .chain(once(JobArgument::Text(text.to_string())))
                .chain(spans.into_iter().map(JobArgument::Span))
                .collect(),
        )
    }

    /// Returns the foreground source window, retaining the last external window while Harper's
    /// overlay owns focus.
    pub fn resolve_focused_window(&mut self) -> Option<isize> {
        let (focused_window, focused_process_id) = focused_window()?;

        if focused_process_id == std::process::id() {
            return self.last_focused_window;
        }

        self.last_focused_window = Some(focused_window);
        Some(focused_window)
    }
}

impl Drop for AutomationService {
    fn drop(&mut self) {
        self.stop_worker_thread();
    }
}

fn apply_suggestion_job(automation: &UIAutomation, mut arguments: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Apply(request)) = arguments.pop() else {
        return JobResult::Err;
    };

    diagnostics::note(request.window, "apply", "started");
    let outcome = match apply_suggestion_in_app(automation, &request) {
        Ok(method) => method.to_owned(),
        Err(error) => format!("failed: {error}"),
    };
    diagnostics::note(request.window, "apply", &outcome);
    JobResult::Applied
}

/// Applies `request` and returns how, or why it could not be applied.
fn apply_suggestion_in_app(
    automation: &UIAutomation,
    request: &ApplySuggestionRequest,
) -> std::result::Result<&'static str, String> {
    let element = text_element_for_window(automation, request.window, Some(&request.expected_text))
        .map_err(|_| "the source text element is no longer available")?;
    let current_text = get_text(&element).map_err(|_| "the source text can no longer be read")?;
    let updated_text = apply_suggestion_to_text(
        &current_text,
        &request.expected_text,
        request.span,
        &request.suggestion,
    )?;

    let typing_error = match type_suggestion(
        request.window,
        &element,
        &current_text,
        request.span,
        &request.suggestion,
    ) {
        Ok(()) if text_changes_from(&element, &current_text) => {
            return Ok("typed over the selection");
        }
        Ok(()) => "typing had no effect",
        Err(error) => error,
    };

    replace_value(&element, &updated_text)
        .map_err(|value_error| format!("{typing_error}; {value_error}"))?;
    if text_changes_from(&element, &current_text) {
        Ok("replaced the whole value")
    } else {
        Err(format!("{typing_error}; replacing the value had no effect"))
    }
}

fn text_changes_from(element: &UIElement, original: &str) -> bool {
    wait_until(Duration::from_millis(1000), || {
        get_text(element).is_ok_and(|text| text != original)
    })
}

/// Replaces the element's whole text, for simple fields that cannot select text.
fn replace_value(element: &UIElement, updated_text: &str) -> std::result::Result<(), String> {
    // Editors in Chromium and Electron apps keep their own document. Overwriting what they display
    // can drop formatting or break the text box.
    if element.get_framework_id().is_ok_and(|id| id == "Chrome") {
        return Err("replacing the whole value is unsafe in this app".into());
    }

    let value_pattern = element
        .get_pattern::<UIValuePattern>()
        .map_err(|_| "the text element has no writable value pattern")?;

    match value_pattern.is_readonly() {
        Ok(true) => Err("the text element is read-only".into()),
        Ok(false) => value_pattern
            .set_value(updated_text)
            .map_err(|error| error.to_string()),
        Err(error) => Err(format!(
            "could not tell whether the text is writable: {error}"
        )),
    }
}

fn apply_suggestion_to_text(
    current_text: &str,
    expected_text: &str,
    span: Span<char>,
    suggestion: &Suggestion,
) -> std::result::Result<String, &'static str> {
    if current_text != expected_text {
        return Err("the source text changed after linting");
    }

    let mut chars = current_text.chars().collect::<Vec<_>>();
    if span.end > chars.len() {
        return Err("the lint span is outside the source text");
    }

    suggestion.apply(span, &mut chars);
    Ok(chars.into_iter().collect())
}

fn get_text(element: &UIElement) -> uiautomation::Result<String> {
    let pattern: UITextPattern = element.get_pattern()?;
    let range = pattern.get_document_range()?;
    range.get_text(-1)
}

/// Matches text providers the user can type into.
///
/// Text that is only displayed, such as a web page or a chat transcript, also exposes the text
/// pattern and can hold keyboard focus, which made Harper lint whole pages. Everything the user
/// can edit reports a value that is not read-only, so elements with a read-only value and plain
/// text labels are excluded.
fn editable_text_condition(automation: &UIAutomation) -> uiautomation::Result<UICondition> {
    let property = |property: UIProperty, value: Variant| {
        automation.create_property_condition(property, value, None)
    };

    let has_text = property(UIProperty::IsTextPatternAvailable, Variant::from(true))?;
    let read_only_value = automation.create_and_condition(
        property(UIProperty::IsValuePatternAvailable, Variant::from(true))?,
        property(UIProperty::ValueIsReadOnly, Variant::from(true))?,
    )?;
    let label = property(
        UIProperty::ControlType,
        Variant::from(ControlType::Text as i32),
    )?;
    let editable = automation.create_and_condition(
        automation.create_not_condition(read_only_value)?,
        automation.create_not_condition(label)?,
    )?;

    automation.create_and_condition(has_text, editable)
}

/// Finds the focused editable text element below `window`.
///
/// Chromium-based apps, including Electron apps, report keyboard focus on both the focused text
/// field and the document that contains it, and a subtree search lists the container first. The
/// element the system itself reports as focused is preferred, falling back to the last (deepest)
/// match, so the text field wins over its container.
///
/// When `expected_text` is provided, unrelated text providers are excluded. Clicking Harper's own
/// popup can take keyboard focus away from the source element before a suggestion is applied, so
/// the search then also accepts an unfocused element that holds exactly the expected text.
fn text_element_for_window(
    automation: &UIAutomation,
    window: isize,
    expected_text: Option<&str>,
) -> uiautomation::Result<UIElement> {
    let root = automation.element_from_handle(Handle::from(window))?;
    let keyboard_condition = automation.create_property_condition(
        UIProperty::HasKeyboardFocus,
        Variant::from(true),
        None,
    )?;
    let focused_condition = automation
        .create_and_condition(editable_text_condition(automation)?, keyboard_condition)?;
    let focused_elements = root.find_all(TreeScope::Subtree, &focused_condition)?;

    let Some(expected) = expected_text else {
        let system_focused = focused_window()
            .filter(|(foreground, _)| *foreground == window)
            .and_then(|_| automation.get_focused_element().ok());
        let is_system_focused = |element: &UIElement| {
            system_focused.as_ref().is_some_and(|focused| {
                automation
                    .compare_elements(element, focused)
                    .unwrap_or(false)
            })
        };

        return focused_elements
            .iter()
            .find(|element| is_system_focused(element))
            .or(focused_elements.last())
            .cloned()
            .ok_or_else(no_text_element);
    };

    let holds_expected_text =
        |element: &UIElement| get_text(element).is_ok_and(|text| text == expected);

    if let Some(element) = focused_elements
        .iter()
        .find(|element| holds_expected_text(element))
    {
        return Ok(element.clone());
    }

    root.find_all(TreeScope::Subtree, &editable_text_condition(automation)?)?
        .into_iter()
        .find(holds_expected_text)
        .ok_or_else(no_text_element)
}

fn no_text_element() -> Error {
    Error::new(uiautomation::errors::ERR_NOTFOUND, "no text element found")
}

fn get_text_job(automation: &UIAutomation, args: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Window(window)) = args.first() else {
        return JobResult::Err;
    };
    let Ok(element) = text_element_for_window(automation, *window, None) else {
        return JobResult::Err;
    };

    get_text(&element).map_or(JobResult::Err, JobResult::String)
}

use std::{ffi::c_void, mem::size_of};

use uiautomation::{Error, Result};
use windows::Win32::System::{
    Com::SAFEARRAY,
    Ole::{
        SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
        SafeArrayGetLBound, SafeArrayGetUBound,
    },
};

struct OwnedSafeArray(*mut SAFEARRAY);

impl Drop for OwnedSafeArray {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = SafeArrayDestroy(self.0);
            }
        }
    }
}

fn bounding_rectangles(range: &UITextRange) -> Result<Vec<(f64, f64, f64, f64)>> {
    let raw: &IUIAutomationTextRange = range.as_ref();
    let array = OwnedSafeArray(unsafe { raw.GetBoundingRectangles()? });

    if array.0.is_null() {
        return Ok(Vec::new());
    }

    let dim = unsafe { SafeArrayGetDim(array.0) };

    if dim != 1 {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY is not one-dimensional",
        ));
    }

    let elem_size = unsafe { SafeArrayGetElemsize(array.0) };

    if elem_size as usize != size_of::<f64>() {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY does not contain f64-sized elements",
        ));
    }

    let lower = unsafe { SafeArrayGetLBound(array.0, 1)? };
    let upper = unsafe { SafeArrayGetUBound(array.0, 1)? };

    if upper < lower {
        return Ok(Vec::new());
    }

    let count = usize::try_from(i64::from(upper) - i64::from(lower) + 1)
        .map_err(|_| Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY is too large"))?;

    if count % 4 != 0 {
        return Err(Error::new(
            uiautomation::errors::ERR_FORMAT,
            "bounding rectangles SAFEARRAY length is not divisible by four",
        ));
    }

    let mut result = Vec::with_capacity(count / 4);

    for rect in 0..count / 4 {
        let mut values = [0.0_f64; 4];

        for (component, value) in values.iter_mut().enumerate() {
            let offset = rect
                .checked_mul(4)
                .and_then(|n| n.checked_add(component))
                .ok_or_else(|| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?;

            let index = i64::from(lower)
                .checked_add(i64::try_from(offset).map_err(|_| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| {
                    Error::new(uiautomation::errors::ERR_FORMAT, "SAFEARRAY index overflow")
                })?;

            unsafe {
                SafeArrayGetElement(array.0, &index, value as *mut f64 as *mut c_void)?;
            }
        }

        result.push((values[0], values[1], values[2], values[3]));
    }

    Ok(result)
}

fn get_bounding_rect_job(automation: &UIAutomation, arguments: Vec<JobArgument>) -> JobResult {
    let Some(JobArgument::Window(window)) = arguments.first() else {
        return JobResult::Err;
    };
    let Some(JobArgument::Text(expected_text)) = arguments.get(1) else {
        return JobResult::Err;
    };
    let Ok(text_element) = text_element_for_window(automation, *window, Some(expected_text)) else {
        return JobResult::Err;
    };

    let Ok(pattern) = text_element.get_pattern::<UITextPattern>() else {
        return JobResult::Err;
    };

    let effective_monitor_scale = get_focused_monitor_scale();
    let bounds = text_element.get_bounding_rectangle().ok();
    let started = Instant::now();
    let mut locator = SpanLocator::new(&pattern, expected_text).with_search_limit(SEARCH_LIMIT);

    let mut rects = Vec::with_capacity(arguments.len().saturating_sub(2));
    let mut not_found = 0;
    let mut off_screen = 0;
    let mut anchor = None;

    for argument in &arguments[2..] {
        let JobArgument::Span(span) = argument else {
            return JobResult::Err;
        };

        let Some(range) = locator.locate(*span) else {
            not_found += 1;
            rects.push(Vec::new());
            continue;
        };

        let found: Vec<_> = bounding_rectangles(&range)
            .unwrap_or_default()
            .into_iter()
            .filter(|rect| is_drawable(*rect, bounds.as_ref()))
            .collect();
        if found.is_empty() {
            off_screen += 1;
        } else if anchor.is_none() {
            anchor = Some((range, found[0]));
        }

        rects.push(
            found
                .into_iter()
                .map(|(x, y, w, h)| {
                    Rect::new(
                        x / effective_monitor_scale,
                        y / effective_monitor_scale,
                        w / effective_monitor_scale,
                        h / effective_monitor_scale,
                    )
                })
                .collect(),
        );
    }

    let moved = anchor.is_some_and(|(range, before)| {
        bounding_rectangles(&range).is_ok_and(|now| now.first() != Some(&before))
    });
    if moved {
        rects.iter_mut().for_each(Vec::clear);
    }

    diagnostics::note(
        *window,
        "underline",
        &format!(
            "{} problems, {not_found} not found, {off_screen} off-screen{}{}, {} ({})",
            rects.len(),
            if moved { ", text was moving" } else { "" },
            if started.elapsed() > SLOW_READ {
                ", slow"
            } else {
                ""
            },
            text_element
                .get_control_type()
                .map_or_else(|_| "unknown control".into(), |kind| format!("{kind:?}")),
            text_element.get_framework_id().unwrap_or_default(),
        ),
    );

    JobResult::GroupedRects(rects)
}

/// Whether a rectangle has a size and touches the text element it is supposed to be in.
fn is_drawable(
    (x, y, width, height): (f64, f64, f64, f64),
    bounds: Option<&uiautomation::types::Rect>,
) -> bool {
    if width <= 0.0 || height <= 0.0 {
        return false;
    }

    // Some providers report no bounds of their own. The range itself was still verified.
    let Some(bounds) = bounds.filter(|bounds| bounds.get_width() > 0 && bounds.get_height() > 0)
    else {
        return true;
    };

    x < f64::from(bounds.get_right())
        && x + width > f64::from(bounds.get_left())
        && y < f64::from(bounds.get_bottom())
        && y + height > f64::from(bounds.get_top())
}

fn focused_window() -> Option<(isize, u32)> {
    let hwnd: HWND = unsafe { GetForegroundWindow() };

    if hwnd.0.is_null() {
        return None;
    }

    let mut process_id = 0;

    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));
    }

    Some((hwnd.0 as isize, process_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    fn slow_job(_: &UIAutomation, _: Vec<JobArgument>) -> JobResult {
        sleep(Duration::from_millis(1500));
        JobResult::String("late".into())
    }

    #[test]
    fn a_stuck_app_never_holds_up_the_overlay() {
        let mut service = AutomationService::create_and_start();
        let started = Instant::now();

        assert!(service.start_job(InFlight::Text, slow_job, Vec::new()));
        assert!(!service.start_job(InFlight::Text, slow_job, Vec::new()));
        assert!(matches!(service.poll(), ReadStep::Pending));
        assert!(started.elapsed() < Duration::from_millis(500));

        let answer = loop {
            match service.poll() {
                ReadStep::Pending if started.elapsed() < Duration::from_secs(20) => {
                    sleep(Duration::from_millis(20));
                }
                step => break step,
            }
        };
        assert!(matches!(answer, ReadStep::Text(text) if text == "late"));
        assert!(matches!(service.poll(), ReadStep::Idle));
    }

    #[test]
    fn answers_for_a_window_the_person_left_are_thrown_away() {
        let mut service = AutomationService::create_and_start();
        assert!(service.start_job(InFlight::Text, slow_job, Vec::new()));
        service.discard_pending();

        let started = Instant::now();
        let answer = loop {
            match service.poll() {
                ReadStep::Pending if started.elapsed() < Duration::from_secs(20) => {
                    sleep(Duration::from_millis(20));
                }
                step => break step,
            }
        };
        assert!(matches!(answer, ReadStep::Idle));
    }
}
