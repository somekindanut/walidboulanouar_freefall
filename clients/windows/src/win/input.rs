//! Input. Background mode: window messages posted to the bound target only
//! (the window under the point, or the target's focused window), checked
//! against the target's pid and start time; the pointer never moves. A plain
//! text line that did not reach a document of a target behind another window
//! is written to that same control with a non-activating `EM_REPLACESEL`
//! message instead (public #3454), never activating the foreground window and
//! never into a password field.
//! Drive mode: SendInput records tagged with EVENT_TAG in dwExtraInfo,
//! refused while the user holds a modifier (keys the agent holds aside), kept
//! on the target's window in Private mode; what the agent holds is tracked
//! and released (`keys::drive`, `Input::release_all`).

use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Input, OpenOutcome, TypedCheck};
use freefall_client_core::plan::{Held, PlannedEvent};
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, VARIANT_TRUE, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationValuePattern, TreeScope_Subtree, UIA_IsPasswordPropertyId, UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, IsWindowEnabled,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS, MOUSEINPUT, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GUITHREADINFO, GWL_STYLE, GetClassNameW, GetCursorPos, GetForegroundWindow, GetGUIThreadInfo,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsChild, IsHungAppWindow, IsWindow,
    IsWindowVisible, PostMessageW, RealGetWindowClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_NULL, WindowFromPoint,
};
use windows::core::{BOOL, Interface};

use super::{monitor, probe};
use crate::background::{self, Msg};
use crate::keys::{self, EXTRA_INFO, Record};
use crate::winlist;

const MAX_ANCESTOR_DEPTH: usize = 40;
/// UIA connection and transaction timeout for this client's own calls.
const UIA_TIMEOUT_MS: u32 = 2_000;
/// How long after a Start-key line the next typing may still see Start come
/// forward (`TypingWatch::after_start_key`). The brain holds the next key
/// line at most 1.5 s, and a planner may wait a little longer.
const START_KEY_FRESH: Duration = Duration::from_secs(5);

/// Holds what the agent holds down in drive mode (so the modifier guard skips
/// it and `release_all` lets go), plus lazy UIA and last-clicked state for
/// background typing (public #1155).
#[derive(Default)]
pub struct WinInput {
    held: Held,
    /// The layout the keys in `held` went down with (public #1561).
    held_layout: keys::HeldLayout<HKL>,
    uia: Option<IUIAutomation>,
    last_clicked: Option<(TargetBinding, isize)>,
    /// When the last drive batch was a Start-key line (`keys::is_start_key`);
    /// any later batch that is not only pauses clears it.
    start_key_at: Option<Instant>,
    /// The read-back of the text the last post typed (`Input::take_typed_check`).
    typed_check: Option<TypedCheck>,
}

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("input: {what}: {e}")
}

/// The window is the bound instance's (same pid, same start time).
fn owned_by(h: HWND, target: TargetBinding) -> bool {
    !h.0.is_null() && probe::pid_of(h) == target.pid && probe::start_time(target.pid) == Some(target.start_time)
}

/// The bound instance owns the foreground window.
fn in_front(target: TargetBinding) -> bool {
    // SAFETY: GetForegroundWindow takes no arguments; the result is checked.
    owned_by(unsafe { GetForegroundWindow() }, target)
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: valid out buffer; stale handles return 0.
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The class a window was made from: `Edit` for a WinForms
/// (`WindowsForms10.EDIT...`) or VCL (`TEdit`) edit, whose own class is not.
fn real_class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: valid out buffer; stale handles return 0.
    let n = unsafe { RealGetWindowClassW(h, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// An `Edit` or `RichEdit*` control by its own class or the one it was made
/// from, so its `ES_*` style bits mean what they say.
fn is_text_control(h: HWND) -> bool {
    winlist::is_text_control_class(&class_name(h)) || winlist::is_text_control_class(&real_class_name(h))
}

fn edit_style(h: HWND) -> u32 {
    // SAFETY: plain style query; stale handles return 0.
    unsafe { GetWindowLongPtrW(h, GWL_STYLE) as u32 }
}

/// `ES_PASSWORD` on an edit of any class (`Edit`, WinForms, VCL, RichEdit).
fn is_password_style(h: HWND) -> bool {
    is_text_control(h) && (edit_style(h) & winlist::ES_PASSWORD) != 0
}

/// Whether UI Automation reports a password field at `h` or anywhere inside
/// it, for every class. Fails closed: true when UIA is missing or the answer
/// cannot be read (public #1155 review).
fn uia_holds_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    let Some(uia) = uia else {
        return true;
    };
    let truth = VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                Anonymous: VARIANT_0_0_0 { boolVal: VARIANT_TRUE },
                ..Default::default()
            }),
        },
    };
    // SAFETY: read-only UIA queries on a window of the target; a VT_BOOL
    // VARIANT owns nothing, so it needs no clear.
    unsafe {
        let Ok(el) = uia.ElementFromHandle(h) else {
            return true;
        };
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(cond) = uia.CreatePropertyCondition(UIA_IsPasswordPropertyId, &truth) else {
            return true;
        };
        match el.FindFirst(TreeScope_Subtree, &cond) {
            Ok(_) => true,
            // No match is an error with a null result in windows-rs.
            Err(e) => e.code().is_err(),
        }
    }
}

/// Password, or possibly password, by style or by UI Automation.
fn may_be_password(uia: Option<&IUIAutomation>, h: HWND) -> bool {
    is_password_style(h) || uia_holds_password(uia, h)
}

unsafe extern "system" fn collect_child(h: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is &mut Vec<HWND> passed by child_windows below.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    out.push(h);
    BOOL(1)
}

/// The target's child windows for the key target. The password state is read
/// (fail closed) for every window the chooser can pick or that sits in the
/// clicked one; any other is marked as one, so it is never picked.
fn child_windows(
    uia: Option<&IUIAutomation>,
    top: HWND,
    target: TargetBinding,
    clicked: Option<isize>,
) -> Vec<winlist::ChildWindow> {
    let mut hwnds: Vec<HWND> = Vec::new();
    // SAFETY: callback pushes into hwnds which outlives the call.
    let _ = unsafe {
        EnumChildWindows(
            Some(top),
            Some(collect_child),
            LPARAM(&mut hwnds as *mut Vec<HWND> as isize),
        )
    };
    let clicked_hwnd = clicked.map(probe::hwnd);
    hwnds
        .into_iter()
        .filter(|&c| owned_by(c, target))
        .map(|c| {
            let text_control = is_text_control(c);
            let style = edit_style(c);
            // SAFETY: plain read-only queries on an owned child window.
            let (visible, enabled, rect, under_clicked) = unsafe {
                let mut r = RECT::default();
                let has_rect = GetWindowRect(c, &mut r).is_ok();
                let under = clicked_hwnd.is_some_and(|ch| ch == c || IsChild(ch, c).as_bool());
                (
                    IsWindowVisible(c).as_bool(),
                    IsWindowEnabled(c).as_bool(),
                    if has_rect { r } else { RECT::default() },
                    under,
                )
            };
            let password = if text_control || under_clicked {
                (text_control && (style & winlist::ES_PASSWORD) != 0) || uia_holds_password(uia, c)
            } else {
                true
            };
            winlist::ChildWindow {
                hwnd: c.0 as isize,
                text_control,
                visible,
                enabled,
                has_area: rect.right > rect.left && rect.bottom > rect.top,
                password,
                read_only: text_control && (style & winlist::ES_READONLY) != 0,
                under_clicked,
            }
        })
        .collect()
}

/// The target's focus window as main defines it (thread focus, then caret,
/// then active, then the topmost window, each the target's). The
/// accessibility tree marks it as focused, so the gate asks before typing
/// into a password field there. `key_target` goes further only when focus
/// and caret are null, and never to a window that is, holds or may be a
/// password field.
pub(super) fn focus_window(target: TargetBinding) -> Result<HWND, String> {
    let windows = probe::windows();
    // File Explorer: its folder window, not the taskbar on top (public #3285).
    let top = winlist::shared_windows(winlist::paint_order(&windows, target), |hwnd| {
        probe::class_name(probe::hwnd(hwnd))
    })
    .last()
    .map(|(h, _)| probe::hwnd(*h))
    .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    // SAFETY: plain queries on a window of the target.
    unsafe {
        let thread = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let candidates = if GetGUIThreadInfo(thread, &mut gui).is_ok() {
            [gui.hwndFocus, gui.hwndCaret, gui.hwndActive].map(|h| h.0 as isize)
        } else {
            [0; 3]
        };
        let h = probe::hwnd(winlist::first_window(&candidates, top.0 as isize));
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        Ok(h)
    }
}

/// Target window for background keys/chars: thread focus or caret first (each
/// must be the target's; focus, caret or active in another process refuses
/// the line, as `focus_window` does), then the last clicked text control, a
/// unique visible writable text child (`RichEditD2DPT`, `Edit`) so outer
/// shells like Windows 11 Notepad never swallow `WM_CHAR`, then main's
/// fallback. A window picked beyond focus and caret is checked again for a
/// password field just before use (fail closed).
fn key_target(
    uia: Option<&IUIAutomation>,
    target: TargetBinding,
    last_clicked: Option<(TargetBinding, isize)>,
) -> Result<winlist::KeyTarget, String> {
    let windows = probe::windows();
    // File Explorer: its folder window, not the taskbar on top (public #3285).
    let top = winlist::shared_windows(winlist::paint_order(&windows, target), |hwnd| {
        probe::class_name(probe::hwnd(hwnd))
    })
    .last()
    .map(|(h, _)| probe::hwnd(*h))
    .ok_or("off_target_window")?;
    // A Store app's input thread is its CoreWindow's, not the frame host's.
    let top = probe::hwnd(probe::owner_of(top).1);
    // SAFETY: plain queries on a window of the target.
    unsafe {
        let thread_id = GetWindowThreadProcessId(top, None);
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let thread = if GetGUIThreadInfo(thread_id, &mut gui).is_ok() {
            let tag = |h: HWND| (h.0 as isize, !h.0.is_null() && owned_by(h, target));
            winlist::ThreadFocus {
                focus: tag(gui.hwndFocus),
                caret: tag(gui.hwndCaret),
                active: tag(gui.hwndActive),
            }
        } else {
            winlist::ThreadFocus::default()
        };
        let last_click = match last_clicked.filter(|(b, _)| *b == target) {
            None => winlist::LastClick::None,
            Some((_, raw)) => {
                let h = probe::hwnd(raw);
                if IsWindow(Some(h)).as_bool() && owned_by(h, target) && (h == top || IsChild(top, h).as_bool()) {
                    winlist::LastClick::Window(raw)
                } else {
                    winlist::LastClick::Lost
                }
            }
        };
        let clicked = match last_click {
            winlist::LastClick::Window(h) => Some(h),
            _ => None,
        };
        // A hung app answers no UIA call: its password state is unknown.
        let uia = if IsHungAppWindow(top).as_bool() { None } else { uia };
        let children = if thread.focus.0 == 0 && thread.caret.0 == 0 {
            child_windows(uia, top, target, clicked)
        } else {
            Vec::new()
        };
        let chosen = winlist::background_key_target(thread, last_click, &children, top.0 as isize)?;
        let h = probe::hwnd(chosen.hwnd());
        if !owned_by(h, target) {
            return Err("off_target_window".into());
        }
        // Read once more right before use: the field may have changed since
        // the list was read.
        if matches!(
            chosen,
            winlist::KeyTarget::ClickedText(_) | winlist::KeyTarget::UniqueText(_) | winlist::KeyTarget::Clicked(_)
        ) && may_be_password(uia, h)
        {
            return Err(winlist::MAY_BE_PASSWORD.into());
        }
        Ok(chosen)
    }
}

#[derive(Clone, Copy)]
enum TextSource {
    TextPattern,
    ValuePattern,
}

struct Readback {
    hwnd: HWND,
    element: IUIAutomationElement,
    /// UI Automation control type of `element`, read before typing.
    control_type: i32,
    source: TextSource,
    before: background::FieldSnapshot,
}

/// True when `el` or any same-process ancestor is a password field, or when
/// that cannot be determined (fail-closed: secrets are never read).
fn is_password_or_under(uia: &IUIAutomation, el: &IUIAutomationElement, pid: u32) -> bool {
    // SAFETY: read-only UIA queries on a live element from this thread's client.
    unsafe {
        if el.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
            return true;
        }
        let Ok(walker) = uia.RawViewWalker() else {
            return true;
        };
        let mut cur = el.clone();
        for _ in 0..MAX_ANCESTOR_DEPTH {
            let Ok(parent) = walker.GetParentElement(&cur) else {
                return false;
            };
            let Ok(parent_pid) = parent.CurrentProcessId() else {
                return true;
            };
            if parent_pid as u32 != pid {
                return false;
            }
            if parent.CurrentIsPassword().map(|b| b.as_bool()).unwrap_or(true) {
                return true;
            }
            cur = parent;
        }
        true
    }
}

fn read_text_pattern(tp: &IUIAutomationTextPattern) -> Option<(String, Option<String>)> {
    let cap = (background::MAX_READBACK_CHARS + 1) as i32;
    // SAFETY: read-only UIA TextPattern queries on a verified non-password element.
    unsafe {
        let doc = tp.DocumentRange().ok()?;
        let doc_text = doc.GetText(cap).ok()?.to_string();
        if doc_text.encode_utf16().count() > background::MAX_READBACK_CHARS {
            return None;
        }
        let selection = match tp.GetSelection() {
            Ok(arr) if arr.Length().ok() == Some(1) => {
                let sel = arr.GetElement(0).ok()?.GetText(cap).ok()?.to_string();
                if sel.encode_utf16().count() > background::MAX_READBACK_CHARS {
                    return None;
                }
                Some(sel)
            }
            _ => None,
        };
        Some((doc_text, selection))
    }
}

fn read_value_pattern(el: &IUIAutomationElement) -> Option<String> {
    // SAFETY: read-only UIA ValuePattern query on a verified non-password element.
    unsafe {
        let vp = el
            .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .ok()?;
        let val = vp.CurrentValue().ok()?.to_string();
        (val.encode_utf16().count() <= background::MAX_READBACK_CHARS).then_some(val)
    }
}

impl Readback {
    /// Whether the control's thread handles a message within
    /// `SETTLE_TIMEOUT_MS`: sent messages are handled when it next pumps,
    /// ahead of the keys still queued (`verify_typed`'s settle step).
    fn thread_answers(&self) -> bool {
        // SAFETY: WM_NULL does nothing; SMTO_ABORTIFHUNG gives up on a hung
        // thread at once. A zero result is a timeout or a dead window.
        unsafe {
            SendMessageTimeoutW(
                self.hwnd,
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                background::SETTLE_TIMEOUT_MS,
                None,
            )
        }
        .0 != 0
    }

    fn read_snapshot(&self, uia: &IUIAutomation, target: TargetBinding) -> Option<background::FieldSnapshot> {
        // SAFETY: plain validity/ownership/privacy checks before reading.
        unsafe {
            if !IsWindow(Some(self.hwnd)).as_bool() || !owned_by(self.hwnd, target) || is_password_style(self.hwnd) {
                return None;
            }
            let pid = self.element.CurrentProcessId().ok()? as u32;
            if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
                return None;
            }
            if is_password_or_under(uia, &self.element, pid) {
                return None;
            }
        }
        match self.source {
            TextSource::TextPattern => {
                // SAFETY: read-only pattern query on the previously verified element.
                let tp = unsafe {
                    self.element
                        .GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                }
                .ok()?;
                read_text_pattern(&tp).map(|(text, selection)| background::FieldSnapshot { text, selection })
            }
            TextSource::ValuePattern => {
                read_value_pattern(&self.element).map(|text| background::FieldSnapshot { text, selection: None })
            }
        }
    }

    fn read_after(&self, uia: &IUIAutomation, target: TargetBinding) -> Option<String> {
        self.read_snapshot(uia, target).map(|s| s.text)
    }
}

fn post(h: HWND, msg: u32, wparam: usize, lparam: isize) -> Result<(), String> {
    // SAFETY: PostMessageW copies the values; the window was checked to be the target's.
    unsafe { PostMessageW(Some(h), msg, WPARAM(wparam), LPARAM(lparam)) }.map_err(err("post"))
}

impl WinInput {
    fn uia(&mut self) -> Option<&IUIAutomation> {
        if self.uia.is_none() {
            // SAFETY: COM (MTA) is initialized by win::init. Without UIA the
            // readback is skipped and every password check fails closed.
            self.uia = unsafe {
                CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))
            }
            .ok();
            // A hung target must not hold a line for UIA's default 20 s per
            // call: a call that times out fails, and failures fail closed.
            if let Some(Ok(uia2)) = self.uia.as_ref().map(|u| u.cast::<IUIAutomation2>()) {
                // SAFETY: plain setters on this client's own UIA object.
                unsafe {
                    let _ = uia2.SetConnectionTimeout(UIA_TIMEOUT_MS);
                    let _ = uia2.SetTransactionTimeout(UIA_TIMEOUT_MS);
                }
            }
        }
        self.uia.as_ref()
    }

    /// The key target's text before typing, or why it cannot be read back
    /// (`background::PASSWORD` for a password field, else an
    /// `observed.unverified` code).
    fn begin_readback(&mut self, h: HWND, target: TargetBinding) -> Result<Readback, &'static str> {
        use background::unverified::{NO_UIA, OTHER_PROCESS, READ_FAILED};
        if is_password_style(h) {
            return Err(background::PASSWORD);
        }
        let uia = self.uia().ok_or(NO_UIA)?;
        // SAFETY: read-only UIA queries; password fields and other processes are refused.
        let el = unsafe { uia.ElementFromHandle(h) }.map_err(|_| READ_FAILED)?;
        let pid = unsafe { el.CurrentProcessId() }.map_err(|_| READ_FAILED)? as u32;
        if pid != target.pid || probe::start_time(pid) != Some(target.start_time) {
            return Err(OTHER_PROCESS);
        }
        let control_type = unsafe { el.CurrentControlType() }.map_err(|_| READ_FAILED)?.0;
        if let Some(why) = background::readback_refusal(control_type, is_password_or_under(uia, &el, pid)) {
            return Err(why);
        }
        if let Ok(tp) = unsafe { el.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) } {
            let (text, selection) = read_text_pattern(&tp).ok_or(READ_FAILED)?;
            return Ok(Readback {
                hwnd: h,
                element: el,
                control_type,
                source: TextSource::TextPattern,
                before: background::FieldSnapshot { text, selection },
            });
        }
        let text = read_value_pattern(&el).ok_or(READ_FAILED)?;
        Ok(Readback {
            hwnd: h,
            element: el,
            control_type,
            source: TextSource::ValuePattern,
            before: background::FieldSnapshot { text, selection: None },
        })
    }

    fn resolve_key_hwnd(
        uia: Option<&IUIAutomation>,
        focus: &mut Option<HWND>,
        target: TargetBinding,
        last_clicked: Option<(TargetBinding, isize)>,
        reject_ambiguous: bool,
    ) -> Result<HWND, String> {
        if let Some(h) = *focus {
            return Ok(h);
        }
        let chosen = key_target(uia, target, last_clicked)?;
        if reject_ambiguous && matches!(chosen, winlist::KeyTarget::AmbiguousText(_)) {
            return Err("type_not_delivered: target window has multiple text fields; click one first".into());
        }
        Ok(*focus.insert(probe::hwnd(chosen.hwnd())))
    }

    /// The posted line `text` did not reach `rb`'s control, a document of a
    /// target behind another window (`background::replace_sel_fallback`): write
    /// it to that same control with a non-activating `EM_REPLACESEL` message
    /// (public #3454). The control is the one the posted line went to
    /// (`key_target`, with its password and ambiguity rules), never one picked
    /// by size. Its password and read-only state are checked again right before
    /// the write, failing closed: a password field, a read-only field, or one
    /// whose state cannot be read is never written here. `Ok(None)`: no write
    /// started, and the posted line's error stands. The same control is read
    /// back after the write.
    fn write_replace_sel(
        uia: &IUIAutomation,
        rb: &Readback,
        text: &str,
        target: TargetBinding,
    ) -> Result<Option<TypedCheck>, String> {
        let h = rb.hwnd;
        // SAFETY: read-only Win32/UIA checks run before one EM_REPLACESEL
        // message to the verified non-password text control of the bound
        // target; `wide` outlives `SendMessageTimeoutW`.
        unsafe {
            // A hung app answers no UIA call: its password state is unknown.
            if !IsWindow(Some(h)).as_bool() || !IsWindowEnabled(h).as_bool() || IsHungAppWindow(h).as_bool() {
                return Ok(None);
            }
            let el = &rb.element;
            let pid = el.CurrentProcessId().ok().map(|p| p as u32);
            let same_instance = owned_by(h, target)
                && pid == Some(target.pid)
                && probe::start_time(target.pid) == Some(target.start_time);
            let password = is_password_style(h)
                || uia_holds_password(Some(uia), h)
                || pid.is_none_or(|p| is_password_or_under(uia, el, p));
            let control_type = el.CurrentControlType().map(|c| c.0).unwrap_or(0);
            let text_control = is_text_control(h);
            // EM_REPLACESEL can bypass ES_READONLY on RichEdit controls, so
            // check both the Win32 style bit and UIA ValuePattern.IsReadOnly
            // (failing closed whenever read-only cannot be read).
            let uia_read_only = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|p| p.CurrentIsReadOnly())
                .map(|b| b.as_bool())
                .unwrap_or(true);
            let read_only = (edit_style(h) & winlist::ES_READONLY) != 0 || uia_read_only;
            let field = background::ReplaceSelField {
                control_type,
                text_control,
                password,
                read_only,
                same_instance,
            };
            if background::replace_sel_refusal(&field).is_some() {
                return Ok(None);
            }
            let Some(wide) = background::replace_sel_utf16(text) else {
                return Ok(None);
            };
            let Some(before) = rb.read_snapshot(uia, target) else {
                return Ok(None);
            };
            let mut result = 0usize;
            let sent = SendMessageTimeoutW(
                h,
                background::EM_REPLACESEL,
                WPARAM(1),
                LPARAM(wide.as_ptr() as isize),
                SMTO_ABORTIFHUNG,
                background::SETTLE_TIMEOUT_MS,
                Some(&mut result),
            );
            if sent.0 == 0 {
                return Err("type_not_delivered: could not write the target control; \
                     look at a new screenshot before typing it again"
                    .to_string());
            }
            let observed = rb.read_after(uia, target);
            background::replace_sel_check(&before, text, observed.as_deref()).map(Some)
        }
    }

    fn background(&mut self, events: &[PlannedEvent], target: TargetBinding) -> Result<&'static str, String> {
        let msgs = background::messages(events)?;
        let expected = background::readback_target(events);
        let has_unicode = background::has_unicode_text(events);
        // Only a click or double line names the window keys go to next, as
        // the core's `clicked` (a drag, hold or scroll leaves it).
        let click_batch = background::is_click_batch(events);
        let takes_keys = msgs.iter().any(|m| matches!(m, Msg::Key { .. } | Msg::Char { .. }));
        let uia = if takes_keys { self.uia().cloned() } else { None };
        let uia = uia.as_ref();
        let mut focus: Option<HWND> = None;
        let mut readback: Option<Readback> = None;
        // Set once the whole click has posted: a refused button-up leaves the
        // core's `clicked` where it was, so the key target stays too.
        let mut clicked_now: Option<isize> = None;

        // A line whose read-back cannot start is unverified (public #3454),
        // except on a password field, which is never read.
        let mut typed_check = None;
        if has_unicode && expected.is_some() {
            let h = Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, true)?;
            match self.begin_readback(h, target) {
                Ok(rb) => readback = Some(rb),
                Err(why) => typed_check = background::check_without_readback(why),
            }
        }

        for m in msgs {
            match m {
                Msg::Mouse { msg, x, y, wparam } => {
                    let screen = POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    };
                    // SAFETY: plain queries; the result is checked before use.
                    let h = unsafe { WindowFromPoint(screen) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    if matches!(
                        msg,
                        background::WM_LBUTTONDOWN | background::WM_RBUTTONDOWN | background::WM_MBUTTONDOWN
                    ) {
                        if click_batch {
                            clicked_now = Some(h.0 as isize);
                        }
                        focus = None;
                    }
                    let mut client = screen;
                    // SAFETY: valid window and out pointer.
                    unsafe {
                        let _ = ScreenToClient(h, &mut client);
                    }
                    post(h, msg, wparam, background::point_lparam(client.x, client.y))?;
                }
                Msg::Wheel { msg, x, y, delta } => {
                    let screen = POINT {
                        x: x.floor() as i32,
                        y: y.floor() as i32,
                    };
                    // SAFETY: as above.
                    let h = unsafe { WindowFromPoint(screen) };
                    if !owned_by(h, target) {
                        return Err("off_target_window".into());
                    }
                    post(
                        h,
                        msg,
                        ((delta as u16) as usize) << 16,
                        background::point_lparam(screen.x, screen.y),
                    )?;
                }
                Msg::Key { msg, vk } => {
                    let h = Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, has_unicode)?;
                    // SAFETY: a pure mapping call.
                    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) };
                    let extended = keys::EXTENDED_VKS.contains(&vk);
                    post(h, msg, vk as usize, background::key_lparam(msg, scan, extended))?;
                }
                Msg::Char { unit } => {
                    let h = Self::resolve_key_hwnd(uia, &mut focus, target, self.last_clicked, true)?;
                    post(h, background::WM_CHAR, unit as usize, 1)?;
                }
                Msg::Sleep { ms } => std::thread::sleep(Duration::from_millis(ms)),
            }
        }

        if let Some(h) = clicked_now {
            self.last_clicked = Some((target, h));
        }
        if let (Some(expected), Some(rb), Some(uia)) = (expected.as_deref(), readback, self.uia.as_ref()) {
            let posted = background::verify_typed(
                &rb.before,
                expected,
                &mut || rb.read_after(uia, target),
                &mut || rb.thread_answers(),
                &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            );
            typed_check = Some(match posted {
                // Nothing arrived at a document behind another window: write
                // to that same control with EM_REPLACESEL instead (public #3454).
                Err(e)
                    if e == background::NOT_DELIVERED
                        && background::replace_sel_fallback(in_front(target), rb.control_type) =>
                {
                    match Self::write_replace_sel(uia, &rb, expected, target)? {
                        Some(check) => check,
                        None => return Err(e),
                    }
                }
                posted => posted?,
            });
        }
        self.typed_check = typed_check;
        Ok("pid-events")
    }
}

fn input(r: &Record) -> Option<INPUT> {
    Some(match *r {
        Record::Mouse { dx, dy, data, flags } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: data as u32,
                    dwFlags: MOUSE_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Key { vk, scan, flags } => INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: KEYBD_EVENT_FLAGS(flags),
                    time: 0,
                    dwExtraInfo: EXTRA_INFO,
                },
            },
        },
        Record::Sleep { .. } => return None,
    })
}

/// One SendInput call; returns how many records Windows accepted.
fn send(records: &[Record]) -> usize {
    let inputs: Vec<INPUT> = records.iter().filter_map(input).collect();
    if inputs.is_empty() {
        return records.len();
    }
    // SAFETY: a slice of fully initialized INPUT records.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) as usize }
}

/// The virtual screen and the foreground thread's keyboard layout.
fn screen_and_layout() -> (keys::VirtualScreen, HKL) {
    // SAFETY: system metrics and the foreground thread's layout are plain reads.
    unsafe {
        let screen = [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ];
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        (screen, GetKeyboardLayout(thread))
    }
}

fn layout_fn(layout: HKL) -> impl Fn(char) -> Option<i16> {
    move |c| {
        let mut units = [0u16; 2];
        // SAFETY: VkKeyScanExW is a pure lookup in the layout.
        (c.encode_utf16(&mut units).len() == 1).then(|| unsafe { VkKeyScanExW(units[0], layout) })
    }
}

impl WinInput {
    fn drive(&mut self, events: &[PlannedEvent], target: Option<TargetBinding>) -> Result<&'static str, String> {
        // Only the batch right after a Start-key line (a `wait` between them
        // aside) may see Start come forward while it types (public #3045).
        let after_start = self.start_key_at.is_some_and(|t| t.elapsed() <= START_KEY_FRESH);
        if !keys::only_pauses(events) {
            self.start_key_at = None;
        }
        // SAFETY: GetAsyncKeyState only reads key state.
        keys::modifier_guard(
            &|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0,
            &keys::held_vks(&self.held),
        )?;
        if let Some(target) = target {
            // Private mode: the pointer and the keys stay on the bound app,
            // as in background mode. Checked before anything is sent.
            let mut cursor = POINT::default();
            // SAFETY: plain reads; results are checked before use.
            let (cursor, front) = unsafe {
                let _ = GetCursorPos(&mut cursor);
                (cursor, GetForegroundWindow())
            };
            let on_target = |x: f64, y: f64| {
                // SAFETY: a plain query; the window is checked against the target.
                owned_by(
                    unsafe {
                        WindowFromPoint(POINT {
                            x: x.floor() as i32,
                            y: y.floor() as i32,
                        })
                    },
                    target,
                )
            };
            keys::require_on_target(
                events,
                (cursor.x as f64, cursor.y as f64),
                &on_target,
                owned_by(front, target),
            )?;
        }
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_batch(front_layout);
        // Checked again before each typed character after the first (#939
        // review): Esc, a takeover, a held modifier or another window in
        // front stops the line within one pause.
        let user_input = monitor::user_input_count;
        // SAFETY: GetAsyncKeyState only reads key state.
        let modifiers =
            |held: &Held| keys::modifier_guard(&|vk| unsafe { GetAsyncKeyState(vk as i32) } < 0, &keys::held_vks(held));
        // SAFETY: a plain read.
        let front = || unsafe { GetForegroundWindow() }.0 as isize;
        let on_target = |w: isize| target.is_none_or(|t| owned_by(HWND(w as *mut _), t));
        let is_start =
            |w: isize| probe::image_path(probe::pid_of(probe::hwnd(w))).is_some_and(|p| keys::is_start_image(&p));
        let mut watch = keys::TypingWatch::new(&user_input, &modifiers, &front, &on_target);
        if after_start {
            watch = watch.after_start_key(&is_start);
        }
        let driven = keys::drive(
            events,
            screen,
            &layout_fn(layout),
            &mut self.held,
            &mut send,
            &mut |ms| std::thread::sleep(Duration::from_millis(ms)),
            &mut |ms, held| {
                std::thread::sleep(Duration::from_millis(ms));
                watch.check(held)
            },
        );
        self.held_layout.after_batch(&self.held, layout);
        driven?;
        if keys::is_start_key(events) {
            self.start_key_at = Some(Instant::now());
        }
        Ok("hid-events")
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "win32"
    }

    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String> {
        self.typed_check = None;
        match mode {
            Mode::Background => {
                self.start_key_at = None;
                self.background(events, target.ok_or("no_target_app")?)
            }
            Mode::Drive => self.drive(events, target),
            Mode::DryRun | Mode::Guide => Err("bad_command: nothing is posted in this mode".into()),
        }
    }

    fn take_typed_check(&mut self) -> Option<TypedCheck> {
        self.typed_check.take()
    }

    fn held(&self) -> Vec<String> {
        self.held.names()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::release_records)
    }

    fn let_go(&mut self) -> Result<Vec<String>, String> {
        self.release_with(keys::let_go_records)
    }

    fn open(
        &mut self,
        target: &str,
        mode: Mode,
        private_target: Option<TargetBinding>,
    ) -> Option<Result<OpenOutcome, String>> {
        Some(open_target_windows(target, mode, private_target))
    }
}

fn open_target_windows(name: &str, mode: Mode, private_target: Option<TargetBinding>) -> Result<OpenOutcome, String> {
    use std::path::{Path, PathBuf};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SW_SHOWNOACTIVATE, SW_SHOWNORMAL};
    use windows::core::{PCWSTR, w};

    use crate::open_target::{self, OpenTarget};

    if matches!(mode, Mode::DryRun | Mode::Guide) {
        return Err("bad_command: nothing is posted in this mode".into());
    }
    let bring_front = mode == Mode::Drive;
    let show_cmd = if bring_front { SW_SHOWNORMAL } else { SW_SHOWNOACTIVATE };

    let input_at_start = monitor::user_input_count();
    if input_at_start == u64::MAX {
        return Err("interrupted: the input hooks are lost".into());
    }

    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    let target = open_target::resolve(name, &home, &|p: &Path| p.is_dir())?;

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let shell_open = |verb: PCWSTR, file: &str| -> bool {
        let w_file = to_wide(file);
        // SAFETY: `verb` is a static wide string and `w_file` is NUL-terminated for this call.
        let res = unsafe {
            ShellExecuteW(
                None,
                verb,
                PCWSTR(w_file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                show_cmd,
            )
        };
        res.0 as isize > 32
    };

    match target {
        OpenTarget::Link(url) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            if !shell_open(w!("open"), &url) {
                return Err(format!("open_failed: could not open link {url}"));
            }
            sleep_interruptible(Duration::from_millis(200), input_at_start, bring_front)?;
            let kind = if url.to_ascii_lowercase().starts_with("mailto:") {
                "draft"
            } else {
                "url"
            };
            Ok(OpenOutcome {
                via: "shell",
                kind: Some(kind),
                opened_app: None,
            })
        }
        OpenTarget::Folder(dir) => {
            if private_target.is_some() {
                return Err("off_target_app".into());
            }
            let s = dir.to_string_lossy();
            if !shell_open(w!("explore"), &s) {
                return Err(format!("open_failed: could not open folder {s}"));
            }
            sleep_interruptible(Duration::from_millis(200), input_at_start, bring_front)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("folder"),
                opened_app: None,
            })
        }
        OpenTarget::App(app) => {
            let start_memo = probe::memo_start_time();
            let pe_cache: std::cell::RefCell<std::collections::HashMap<String, Vec<String>>> =
                std::cell::RefCell::new(std::collections::HashMap::new());
            let pe_names = |path: &str| -> Vec<String> {
                let key = path.to_ascii_lowercase();
                pe_cache
                    .borrow_mut()
                    .entry(key)
                    .or_insert_with(|| read_pe_version_names(path))
                    .clone()
            };
            let finish_existing = |found: winlist::AppWindowMatch| -> Result<OpenOutcome, String> {
                if bring_front {
                    bring_window_to_front(probe::hwnd(found.hwnd), found.iconic);
                    sleep_interruptible(Duration::from_millis(120), input_at_start, true)?;
                }
                Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("app"),
                    opened_app: bring_front.then(|| app_display_name(&found.image_path)).flatten(),
                })
            };

            let raws = probe::raw_windows();

            // Layer 1: Generic browser request ("browser", "default browser", "浏览器")
            // resolves dynamically via Windows UserChoice registry (never in Private mode).
            if private_target.is_none() && open_target::is_generic_browser_request(&app) {
                let default_exe = default_browser_exe();
                let default_str = default_exe.as_ref().map(|p| p.to_string_lossy().into_owned());
                let query = winlist::AppWindowQuery {
                    exe_names: match &default_str {
                        Some(p) => open_target::running_exe_candidates(&app, None, Some(p)),
                        None => vec!["msedge.exe".into()],
                    },
                    install_exe_paths: default_str.iter().cloned().collect(),
                    display_names: Vec::new(),
                    private_target: None,
                };
                if let Some(found) = winlist::find_app_window(&raws, &query, &probe::image_path, &start_memo, &pe_names)
                {
                    return finish_existing(found);
                }
                // SAFETY: read-only foreground query.
                let before_fg = unsafe { GetForegroundWindow() }.0 as isize;
                let launch_target = default_str.as_deref().unwrap_or("msedge.exe");
                if !shell_open(w!("open"), launch_target) {
                    return Err(format!("open_not_found: app {app:?} not found"));
                }
                let matched = wait_for_launched_window(&query, before_fg, bring_front, input_at_start, &pe_names)?;
                return Ok(OpenOutcome {
                    via: "shell",
                    kind: Some("app"),
                    opened_app: bring_front
                        .then(|| matched.as_deref().and_then(app_display_name))
                        .flatten(),
                });
            }

            // Layer 2a: Fast-path running-window match (direct name + built-in Windows aliases)
            // without touching Start Menu, Desktop, Registry, or PE files.
            let fast_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates(&app, None, None),
                install_exe_paths: Vec::new(),
                display_names: Vec::new(),
                private_target,
            };
            if let Some(found) =
                winlist::find_app_window(&raws, &fast_query, &probe::image_path, &start_memo, &pe_names)
            {
                return finish_existing(found);
            }

            // Layer 2b + 3: Dynamic local discovery across Start Menu `.lnk`, Desktop `.lnk`,
            // and Registry `App Paths`, followed by 3-tier existing-window matching (resolved
            // exe + Squirrel `--processStart`, install-root launcher match, and PE version info).
            let shortcut = find_shortcut(&app);
            let lnk_info = shortcut.as_ref().and_then(|(_, p)| resolve_shortcut_info(p));
            let expanded_lnk_target = lnk_info
                .as_ref()
                .map(|i| open_target::expand_env_vars(&i.target, &|k| std::env::var(k).ok()));
            let app_paths_exe = if shortcut.is_none() || expanded_lnk_target.is_none() {
                find_app_paths_exe(&app).map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            let mut install_exe_paths = Vec::new();
            if let Some(t) = &expanded_lnk_target {
                install_exe_paths.push(t.clone());
            }
            if let Some(p) = &app_paths_exe {
                install_exe_paths.push(p.clone());
            }
            let mut display_names = vec![app.clone()];
            if let Some((stem, _)) = &shortcut
                && !stem.eq_ignore_ascii_case(&app)
            {
                display_names.push(stem.clone());
            }
            let full_query = winlist::AppWindowQuery {
                exe_names: open_target::running_exe_candidates(&app, lnk_info.as_ref(), app_paths_exe.as_deref()),
                install_exe_paths,
                display_names,
                private_target,
            };
            if let Some(found) =
                winlist::find_app_window(&raws, &full_query, &probe::image_path, &start_memo, &pe_names)
            {
                return finish_existing(found);
            }

            // Private mode fails closed: never launch a separate process when bound to a target.
            if private_target.is_some() {
                return Ok(OpenOutcome {
                    via: "already-open",
                    kind: Some("app"),
                    opened_app: None,
                });
            }

            // Capture foreground HWND before launching so Drive mode can detect a new window.
            // SAFETY: read-only foreground query.
            let before_fg = unsafe { GetForegroundWindow() }.0 as isize;
            let mut launched = false;

            // Launch priority: (1) `.lnk` shortcut, (2) Registry `App Paths`, (3) built-in system app.
            if let Some((_, lnk_path)) = &shortcut {
                let s = lnk_path.to_string_lossy();
                if shell_open(w!("open"), &s) {
                    launched = true;
                }
            }
            if !launched
                && let Some(exe) = &app_paths_exe
                && shell_open(w!("open"), exe)
            {
                launched = true;
            }
            if !launched
                && let Some(exe) = open_target::builtin_windows_app(&app)
                && shell_open(w!("open"), exe)
            {
                launched = true;
            }
            if !launched {
                return Err(format!("open_not_found: app {app:?} not found"));
            }

            let matched = wait_for_launched_window(&full_query, before_fg, bring_front, input_at_start, &pe_names)?;
            Ok(OpenOutcome {
                via: "shell",
                kind: Some("app"),
                opened_app: bring_front
                    .then(|| matched.as_deref().and_then(app_display_name))
                    .flatten(),
            })
        }
    }
}

fn app_display_name(image_path: &str) -> Option<String> {
    let file = image_path.rsplit(['\\', '/']).next().unwrap_or(image_path);
    let stem = file
        .strip_suffix(".exe")
        .or_else(|| file.strip_suffix(".EXE"))
        .unwrap_or(file)
        .trim();
    (!stem.is_empty() && stem.len() <= 256 && !stem.chars().any(char::is_control)).then(|| stem.to_string())
}

fn sleep_interruptible(duration: Duration, input_at_start: u64, interrupt_on_input: bool) -> Result<(), String> {
    let deadline = Instant::now() + duration;
    loop {
        let count = monitor::user_input_count();
        if count == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if interrupt_on_input && count != input_at_start {
            return Err("interrupted: user input while opening".into());
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(());
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

fn bring_window_to_front(h: HWND, iconic: bool) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        ASFW_ANY, AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, IsHungAppWindow, IsIconic,
        SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };

    // SAFETY: Win32 window activation calls on a live HWND from EnumWindows.
    unsafe {
        if iconic || IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        } else {
            let _ = ShowWindow(h, SW_SHOW);
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
        if GetForegroundWindow() == h {
            return;
        }
        // Windows' foreground lock may hold back SetForegroundWindow when our
        // process is not foreground. Briefly attach to a responsive foreground
        // window's input queue (never a hung window), then always detach.
        let fg = GetForegroundWindow();
        if fg.is_invalid() || IsHungAppWindow(fg).as_bool() || IsHungAppWindow(h).as_bool() {
            return;
        }
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let cur_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let _ = BringWindowToTop(h);
        let _ = SetForegroundWindow(h);
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }
    }
}

fn wait_for_launched_window(
    query: &winlist::AppWindowQuery,
    before_fg: isize,
    bring_front: bool,
    input_at_start: u64,
    pe_names: &dyn Fn(&str) -> Vec<String>,
) -> Result<Option<String>, String> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible, WS_EX_TOOLWINDOW,
    };

    let self_pid = std::process::id();
    let started = Instant::now();
    let deadline = started + Duration::from_millis(2500);
    while Instant::now() < deadline {
        let count = monitor::user_input_count();
        if count == u64::MAX {
            return Err("interrupted: the input hooks are lost".into());
        }
        if bring_front && count != input_at_start {
            return Err("interrupted: user input while opening".into());
        }
        let raws = probe::raw_windows();
        let start_memo = probe::memo_start_time();
        if let Some(found) = winlist::find_app_window(&raws, query, &probe::image_path, &start_memo, pe_names) {
            if bring_front {
                bring_window_to_front(probe::hwnd(found.hwnd), found.iconic);
            }
            sleep_interruptible(Duration::from_millis(180), input_at_start, bring_front)?;
            return Ok(Some(found.image_path));
        }
        // Fallback: if a real-sized non-shell foreground window appears after a
        // brief grace period, finish waiting without leaking its unverified name.
        if bring_front && query.private_target.is_none() && started.elapsed() >= Duration::from_millis(300) {
            // SAFETY: read-only foreground, style, and bounds queries.
            let fg = unsafe { GetForegroundWindow() };
            let fg_raw = fg.0 as isize;
            if fg_raw != 0 && fg_raw != before_fg {
                let (fg_pid, _) = probe::owner_of(fg);
                let mut rect = RECT::default();
                let (ex, vis, iconic, has_rect) = unsafe {
                    (
                        GetWindowLongPtrW(fg, GWL_EXSTYLE) as u32,
                        IsWindowVisible(fg).as_bool(),
                        IsIconic(fg).as_bool(),
                        GetWindowRect(fg, &mut rect).is_ok(),
                    )
                };
                let is_tool = ex & WS_EX_TOOLWINDOW.0 != 0;
                let large_enough = has_rect
                    && rect.right.saturating_sub(rect.left) >= 64
                    && rect.bottom.saturating_sub(rect.top) >= 64;
                if fg_pid != 0
                    && fg_pid != self_pid
                    && vis
                    && !iconic
                    && large_enough
                    && !is_tool
                    && !winlist::is_shell_window(&probe::class_name(fg))
                {
                    sleep_interruptible(Duration::from_millis(180), input_at_start, bring_front)?;
                    return Ok(None);
                }
            }
        }
        sleep_interruptible(Duration::from_millis(50), input_at_start, bring_front)?;
    }
    Ok(None)
}

fn read_pe_version_names(path: &str) -> Vec<String> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    crate::open_target::pe_version_names(&mut file)
}

fn read_reg_sz(root: windows::Win32::System::Registry::HKEY, subkey: &str, value_name: Option<&str>) -> Option<String> {
    use windows::Win32::System::Registry::{RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::PCWSTR;

    let w_sub: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let w_val: Option<Vec<u16>> = value_name.map(|v| v.encode_utf16().chain(std::iter::once(0)).collect());
    let val_ptr = w_val.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr()));
    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut byte_len: u32 = 0;
    // SAFETY: queries required buffer size with null output buffer.
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            val_ptr,
            flags,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if err.is_err() || byte_len == 0 || byte_len > 8192 {
        return None;
    }
    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut written = (buf.len() * 2) as u32;
    // SAFETY: `buf` is valid for `written` bytes.
    let err = unsafe {
        RegGetValueW(
            root,
            PCWSTR(w_sub.as_ptr()),
            val_ptr,
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut written),
        )
    };
    if err.is_err() {
        return None;
    }
    let units = (written as usize / 2).min(buf.len());
    let end = buf[..units].iter().position(|&u| u == 0).unwrap_or(units);
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn default_browser_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let env = |k: &str| std::env::var(k).ok();
    let parse_existing = |cmd: &str| -> Option<PathBuf> {
        let exe = crate::open_target::parse_command_exe(cmd, &env)?;
        let p = PathBuf::from(&exe);
        (p.is_absolute() && p.is_file()).then_some(p)
    };

    for scheme in ["https", "http"] {
        let sub = format!(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\{scheme}\UserChoice");
        if let Some(prog_id) = read_reg_sz(HKEY_CURRENT_USER, &sub, Some("ProgId"))
            && prog_id.len() <= 256
            && !prog_id.contains(['\\', '/', '\0'])
            && !prog_id.contains("..")
            && !prog_id.chars().any(char::is_control)
        {
            let classes_key = format!(r"Software\Classes\{prog_id}\shell\open\command");
            let hkcr_key = format!(r"{prog_id}\shell\open\command");
            for (root, key) in [
                (HKEY_CURRENT_USER, classes_key.as_str()),
                (HKEY_LOCAL_MACHINE, classes_key.as_str()),
                (HKEY_CLASSES_ROOT, hkcr_key.as_str()),
            ] {
                if let Some(cmd) = read_reg_sz(root, key, None)
                    && let Some(exe) = parse_existing(&cmd)
                {
                    return Some(exe);
                }
            }
        }
    }

    for scheme in ["https", "http"] {
        let hkcr_key = format!(r"{scheme}\shell\open\command");
        if let Some(cmd) = read_reg_sz(HKEY_CLASSES_ROOT, &hkcr_key, None)
            && let Some(exe) = parse_existing(&cmd)
        {
            return Some(exe);
        }
    }
    None
}

fn find_app_paths_exe(app: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let needle = app.trim();
    if needle.is_empty()
        || needle.len() > 128
        || needle.contains(['\\', '/', '\0'])
        || needle.contains("..")
        || needle.chars().any(char::is_control)
    {
        return None;
    }
    let env = |k: &str| std::env::var(k).ok();
    let keys: Vec<String> = if needle.to_ascii_lowercase().ends_with(".exe") {
        vec![needle.to_string()]
    } else {
        vec![format!("{needle}.exe"), needle.to_string()]
    };
    for key_name in keys {
        let sub = format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{key_name}");
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            if let Some(val) = read_reg_sz(root, &sub, None)
                && let Some(exe) = crate::open_target::parse_command_exe(&val, &env)
            {
                let p = PathBuf::from(&exe);
                if p.is_absolute() && p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn resolve_shortcut_info(lnk: &std::path::Path) -> Option<crate::open_target::LnkInfo> {
    // Cap the read at 256 KB; real Windows `.lnk` files are a few KB.
    let meta = std::fs::metadata(lnk).ok()?;
    if meta.len() > 256 * 1024 {
        return None;
    }
    let bytes = std::fs::read(lnk).ok()?;
    crate::open_target::parse_lnk(&bytes)
}

fn collect_lnk_entries(roots: Vec<std::path::PathBuf>, max_depth: usize) -> Vec<(String, std::path::PathBuf)> {
    const MAX_DIRS: usize = 512;
    const MAX_ENTRIES: usize = 4096;

    let mut stack: Vec<(std::path::PathBuf, usize)> = roots.into_iter().rev().map(|r| (r, 0)).collect();
    let mut seen_stems: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut entries: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut visited_dirs: usize = 0;
    let mut visited_entries: usize = 0;
    while let Some((dir, depth)) = stack.pop() {
        if depth > max_depth || visited_dirs >= MAX_DIRS || visited_entries >= MAX_ENTRIES {
            continue;
        }
        visited_dirs += 1;
        let Ok(read) = std::fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            visited_entries += 1;
            if visited_entries > MAX_ENTRIES {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() && !ft.is_symlink() && depth < max_depth {
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                let key = stem.trim().to_lowercase();
                if !key.is_empty() && seen_stems.insert(key) {
                    entries.push((stem.to_string(), path));
                }
            }
        }
    }
    entries
}

fn find_shortcut(app: &str) -> Option<(String, std::path::PathBuf)> {
    use std::path::PathBuf;

    // 1. Start Menu Programs (user scope before machine scope).
    let mut start_menu = Vec::new();
    if let Some(ad) = std::env::var_os("APPDATA") {
        start_menu.push(PathBuf::from(ad).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(pd) = std::env::var_os("ProgramData") {
        start_menu.push(PathBuf::from(pd).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    let start_entries = collect_lnk_entries(start_menu, 6);
    if let Some(hit) = crate::open_target::pick_shortcut(&start_entries, app) {
        return Some(hit);
    }

    // 2. Desktop top-level shortcuts only (depth 0; never recurse into user folders).
    let mut desktop = Vec::new();
    if let Some(up) = std::env::var_os("USERPROFILE") {
        desktop.push(PathBuf::from(up).join("Desktop"));
    }
    if let Some(pub_dir) = std::env::var_os("PUBLIC") {
        desktop.push(PathBuf::from(pub_dir).join("Desktop"));
    }
    let desktop_entries = collect_lnk_entries(desktop, 0);
    crate::open_target::pick_shortcut(&desktop_entries, app)
}

type Records = fn(&Held, keys::VirtualScreen, &dyn Fn(char) -> Option<i16>) -> Vec<keys::Record>;

impl WinInput {
    fn release_with(&mut self, records_for: Records) -> Result<Vec<String>, String> {
        if self.held.is_empty() {
            return Ok(Vec::new());
        }
        let names = self.held.names();
        let (screen, front_layout) = screen_and_layout();
        let layout = self.held_layout.for_release(front_layout);
        let records = records_for(&self.held, screen, &layout_fn(layout));
        // Forget them either way: retrying a blocked release would only repeat.
        self.held.clear();
        if send(&records) < records.len() {
            return Err(format!("input: Windows blocked releasing {}", names.join(", ")));
        }
        Ok(names)
    }
}
