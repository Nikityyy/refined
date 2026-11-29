//! Windows selection capture and replacement.
//!
//! The selection is read by sending Ctrl+C, which replaces the clipboard, so
//! the clipboard is saved first ([`ClipboardSnapshot`]) and put back once the
//! result is pasted or the palette closes. The result itself is offered with
//! delayed rendering: the editor's request for the data tells Refined that
//! the paste happened, so the saved clipboard returns neither too early,
//! which would paste the old contents, nor never.

use std::ptr;
use std::sync::{Condvar, Mutex, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData, GetClipboardOwner,
    GetClipboardSequenceNumber, GetOpenClipboardWindow, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetActiveWindow, GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_C, VK_CONTROL, VK_LSHIFT, VK_MENU,
    VK_RSHIFT, VK_V, VK_Z,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetForegroundWindow, GetMessageW,
    GetWindowThreadProcessId, RegisterClassW, SendMessageTimeoutW, SetForegroundWindow,
    HWND_MESSAGE, MSG, SMTO_ABORTIFHUNG, WINDOW_EX_STYLE, WINDOW_STYLE, WM_DESTROYCLIPBOARD,
    WM_NULL, WM_RENDERALLFORMATS, WM_RENDERFORMAT, WNDCLASSW,
};

const CF_UNICODETEXT: u32 = 13;
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;
const CF_LOCALE: u32 = 16;
const CF_DIBV5: u32 = 17;

#[derive(Debug, Clone)]
pub struct CapturedSelection {
    pub text: String,
    pub target_hwnd: HWND,
    pub source: crate::hud::Source,
    pub snapshot: Option<ClipboardSnapshot>,
}

/// Reads the copied text, with `<sub>` and `<sup>` tags restored from the
/// HTML or RTF copy of the same selection (Word, browsers, Acrobat).
fn get_selection_text() -> Option<String> {
    unsafe {
        let html_format = RegisterClipboardFormatW(w!("HTML Format"));
        let rtf_format = RegisterClipboardFormatW(w!("Rich Text Format"));
        if !open_clipboard(None) {
            return None;
        }
        let text = read_unicode_text();
        let html = (html_format != 0)
            .then(|| read_bytes(html_format))
            .flatten()
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        let rtf = (rtf_format != 0).then(|| read_bytes(rtf_format)).flatten();
        let _ = CloseClipboard();
        let text = text?;
        Some(crate::rich_text::mark_scripts(&text, html.as_deref(), rtf.as_deref()).unwrap_or(text))
    }
}

/// Copies one clipboard format while the clipboard is open, up to its
/// first NUL byte.
unsafe fn read_bytes(format: u32) -> Option<Vec<u8>> {
    let mut bytes = read_global(format)?;
    bytes.truncate(bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len()));
    Some(bytes)
}

/// Copies one memory-backed clipboard format while the clipboard is open.
unsafe fn read_global(format: u32) -> Option<Vec<u8>> {
    if IsClipboardFormatAvailable(format).is_err() {
        return None;
    }
    let hmem = HGLOBAL(GetClipboardData(format).ok()?.0);
    let ptr = GlobalLock(hmem) as *const u8;
    if ptr.is_null() {
        return None;
    }
    let bytes = std::slice::from_raw_parts(ptr, GlobalSize(hmem)).to_vec();
    let _ = GlobalUnlock(hmem);
    Some(bytes)
}

/// Reads CF_UNICODETEXT while the clipboard is open.
unsafe fn read_unicode_text() -> Option<String> {
    let bytes = read_global(CF_UNICODETEXT)?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect();
    Some(String::from_utf16_lossy(&units))
}

/// Reads Unicode text currently in the Windows clipboard.
pub fn get_clipboard_text() -> Option<String> {
    unsafe {
        open_clipboard(None).then(|| {
            let text = read_unicode_text();
            let _ = CloseClipboard();
            text
        })?
    }
}

/// Another app may hold the clipboard for a moment.
unsafe fn open_clipboard(owner: Option<HWND>) -> bool {
    for _ in 0..10 {
        if OpenClipboard(owner).is_ok() {
            return true;
        }
        sleep(Duration::from_millis(8));
    }
    false
}

/// Sets Unicode text into the Windows clipboard.
pub fn set_clipboard_text(text: &str) -> bool {
    write_clipboard(&[(CF_UNICODETEXT, utf16_bytes(text))], clipboard_owner(), false)
}

fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// Replaces the clipboard with `formats`. `private` keeps the contents out
/// of the clipboard history (Win+V), cloud sync, and clipboard managers.
fn write_clipboard(formats: &[(u32, Vec<u8>)], owner: Option<HWND>, private: bool) -> bool {
    unsafe {
        if !open_clipboard(owner) {
            return false;
        }
        let written = EmptyClipboard().is_ok()
            && formats.iter().all(|(format, bytes)| set_clipboard_bytes(*format, bytes))
            && (!private || mark_private());
        let _ = CloseClipboard();
        written
    }
}

/// The formats Windows documents for keeping data out of the clipboard
/// history and cloud clipboard, and the one clipboard managers honor.
unsafe fn mark_private() -> bool {
    [
        w!("ExcludeClipboardContentFromMonitorProcessing"),
        w!("CanIncludeInClipboardHistory"),
        w!("CanUploadToCloudClipboard"),
    ]
    .into_iter()
    .all(|name| {
        let format = RegisterClipboardFormatW(name);
        format != 0 && set_clipboard_bytes(format, &0u32.to_le_bytes())
    })
}

/// Transfers ownership to Windows on success and frees the allocation on error.
unsafe fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> bool {
    let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) else {
        return false;
    };
    let target = GlobalLock(mem);
    if !target.is_null() {
        ptr::copy_nonoverlapping(bytes.as_ptr(), target.cast(), bytes.len());
        let _ = GlobalUnlock(mem);
        if SetClipboardData(format, Some(HANDLE(mem.0))).is_ok() {
            return true;
        }
    }
    let _ = GlobalFree(Some(mem));
    false
}

/// The clipboard as it was before the shortcut: text, rich text, images,
/// and copied files. Other formats only repeat these in another form or
/// belong to the app that copied them.
#[derive(Debug, Clone)]
pub struct ClipboardSnapshot {
    sequence: u32,
    formats: Vec<(u32, Vec<u8>)>,
}

/// The whole snapshot is skipped above this size, such as a huge image.
const SNAPSHOT_LIMIT: usize = 64 << 20;

impl ClipboardSnapshot {
    /// None when the clipboard holds nothing that can be put back.
    fn take() -> Option<Self> {
        unsafe {
            let sequence = GetClipboardSequenceNumber();
            if !open_clipboard(None) {
                return None;
            }
            let empty = CountClipboardFormats() == 0;
            let named = [
                w!("HTML Format"),
                w!("Rich Text Format"),
                w!("PNG"),
                w!("Preferred DropEffect"),
                w!("Shell IDList Array"),
            ]
            .map(|name| RegisterClipboardFormatW(name));
            let mut size = 0;
            let mut formats = Vec::new();
            for format in [CF_UNICODETEXT, CF_LOCALE, CF_DIBV5, CF_DIB, CF_HDROP]
                .into_iter()
                .chain(named.into_iter().filter(|format| *format != 0))
            {
                if let Some(bytes) = read_global(format) {
                    size += bytes.len();
                    formats.push((format, bytes));
                }
            }
            let _ = CloseClipboard();
            (size <= SNAPSHOT_LIMIT && (empty || !formats.is_empty()))
                .then_some(Self { sequence, formats })
        }
    }

    fn restore(&self, owner: Option<HWND>) -> bool {
        write_clipboard(&self.formats, owner, true)
    }

    /// Puts the clipboard back after the palette closed without pasting,
    /// if the shortcut's copy changed it. A later copy in another app is
    /// left alone.
    pub fn restore_if_copied_by(self, target_hwnd: HWND) -> bool {
        unsafe {
            if GetClipboardSequenceNumber() == self.sequence {
                return false;
            }
            // Apps that copy without naming a window leave no owner.
            let owner = process_of(GetClipboardOwner().unwrap_or_default());
            if owner != 0 && owner != process_of(target_hwnd) {
                return false;
            }
        }
        self.restore(clipboard_owner())
    }
}

fn process_of(hwnd: HWND) -> u32 {
    if hwnd.0.is_null() {
        return 0;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn key_event(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let flags = if up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_control_key(key: VIRTUAL_KEY, release_modifiers: bool) -> bool {
    let mut inputs = Vec::with_capacity(7);
    if release_modifiers {
        inputs.extend(
            [VK_MENU, VK_LSHIFT, VK_RSHIFT]
                .into_iter()
                .filter(|modifier| unsafe { GetAsyncKeyState(i32::from(modifier.0)) } < 0)
                .map(|modifier| key_event(modifier, true)),
        );
    }
    inputs.extend([
        key_event(VK_CONTROL, false),
        key_event(key, false),
        key_event(key, true),
        key_event(VK_CONTROL, true),
    ]);
    unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32 }
}

/// Most apps answer Ctrl+C within this time. Without an answer by then,
/// the palette opens with the clipboard text while [`PendingSelection`]
/// keeps watching for a slow app's copy.
const QUICK_COPY: Duration = Duration::from_millis(60);
/// Heavy documents can take longer; the first copy gets this long in total.
const FIRST_COPY: Duration = Duration::from_millis(120);
/// A second Ctrl+C for apps that dropped the first, with its own budget.
const SECOND_COPY: Duration = Duration::from_millis(300);

fn clipboard_changed(old_seq: u32, budget: Duration, poll: Duration, since: Instant) -> bool {
    while since.elapsed() < budget {
        if unsafe { GetClipboardSequenceNumber() } != old_seq {
            return true;
        }
        sleep(poll);
    }
    unsafe { GetClipboardSequenceNumber() != old_seq }
}

/// Captures the selected text and the target window. Without a quick
/// answer to Ctrl+C, returns the clipboard text at once, together with a
/// [`PendingSelection`] that finishes checking for a selection. Returns
/// None only when focus moved away during the capture.
pub fn capture_selection_with_window() -> Option<(CapturedSelection, Option<PendingSelection>)> {
    use crate::hud::Source;
    let target_hwnd = unsafe { GetForegroundWindow() };
    if target_hwnd.0.is_null() {
        return None;
    }
    let snapshot = ClipboardSnapshot::take();
    let old_seq = snapshot
        .as_ref()
        .map_or_else(|| unsafe { GetClipboardSequenceNumber() }, |snapshot| snapshot.sequence);
    send_control_key(VK_C, true);
    let started = Instant::now();
    let changed = clipboard_changed(old_seq, QUICK_COPY, Duration::from_millis(4), started);
    if unsafe { GetForegroundWindow() } != target_hwnd {
        if let Some(snapshot) = snapshot {
            snapshot.restore_if_copied_by(target_hwnd);
        }
        return None;
    }
    // Without a selection the copy changed nothing, so the clipboard still
    // holds what the user copied earlier. Images and files carry no text.
    let text = get_selection_text().filter(|text| !text.trim().is_empty());
    let source = match (&text, changed) {
        (None, _) => Source::Nothing,
        (Some(_), true) => Source::Selection,
        (Some(_), false) => Source::Clipboard,
    };
    let capture = CapturedSelection {
        text: text.unwrap_or_default(),
        target_hwnd,
        source,
        snapshot,
    };
    let pending = (!changed).then_some(PendingSelection {
        target_hwnd,
        old_seq,
        started,
    });
    Some((capture, pending))
}

/// The rest of the selection check after the palette has opened.
pub struct PendingSelection {
    target_hwnd: HWND,
    old_seq: u32,
    started: Instant,
}

impl PendingSelection {
    /// Waits out the copy budgets. Returns the selected text if a slow app
    /// answered after all, or None when nothing was selected.
    pub fn finish(self) -> Option<String> {
        let mut changed =
            clipboard_changed(self.old_seq, FIRST_COPY, Duration::from_millis(8), self.started);
        if !changed {
            if unsafe { GetForegroundWindow() } == self.target_hwnd {
                send_control_key(VK_C, true);
                let second = Instant::now();
                changed =
                    clipboard_changed(self.old_seq, SECOND_COPY, Duration::from_millis(16), second);
            } else {
                // The palette has focus, so a second copy would not reach the
                // editor. The first one, already queued there, gets the time.
                changed = clipboard_changed(
                    self.old_seq,
                    FIRST_COPY + SECOND_COPY,
                    Duration::from_millis(16),
                    self.started,
                );
            }
        }
        changed
            .then(get_selection_text)
            .flatten()
            .filter(|text| !text.trim().is_empty())
    }
}

/// The clipboard formats of a result: HTML when it has formatting, and
/// always plain text with Windows line breaks.
fn refinement_formats(text: &str) -> Vec<(u32, Vec<u8>)> {
    let rich = crate::rich_text::render(text);
    let plain = rich.as_ref().map_or(text, |rich| rich.plain.as_str());
    let normalized = plain.replace("\r\n", "\n").replace('\n', "\r\n");
    let mut formats = Vec::with_capacity(2);
    if let Some(rich) = &rich {
        let html = unsafe { RegisterClipboardFormatW(w!("HTML Format")) };
        if html != 0 {
            formats.push((html, rich.html.as_bytes().to_vec()));
        }
    }
    formats.push((CF_UNICODETEXT, utf16_bytes(&normalized)));
    formats
}

/// Copies a refinement with the same clipboard formats used for in-place replacement.
pub fn copy_refinement(text: &str) -> bool {
    write_clipboard(&refinement_formats(text), clipboard_owner(), false)
}

fn clipboard_owner() -> Option<HWND> {
    let owner = unsafe { GetActiveWindow() };
    (!owner.0.is_null()).then_some(owner)
}

/// Pastes `new_text` into the target window. Returns false when it could
/// not be sent; the clipboard is then unchanged. Otherwise `done` later
/// learns whether the editor read the result. When it did, `restore` goes
/// back on the clipboard; when not, the result stays there for Ctrl+V.
/// `restore` is taken only when the paste was sent.
pub fn replace_selection_in_target(
    target_hwnd: HWND,
    new_text: &str,
    restore: &mut Option<ClipboardSnapshot>,
    done: Box<dyn FnOnce(bool) + Send>,
) -> bool {
    if !focus_target(target_hwnd) {
        return false;
    }
    let formats = refinement_formats(new_text);
    let has_html = formats.len() > 1;
    if !has_html && crate::word::insert_text(target_hwnd, new_text) == Some(true) {
        // Inserted without the clipboard; only the capture's copy is undone.
        if let Some(snapshot) = restore.take() {
            snapshot.restore_if_copied_by(target_hwnd);
        }
        done(true);
        return true;
    }
    let Some(offer) = paste_owner::offer(formats, process_of(target_hwnd)) else {
        return false;
    };
    if unsafe { GetForegroundWindow() } != target_hwnd {
        offer.withdraw(restore.as_ref());
        return false;
    }
    let sent = match has_html.then(|| crate::word::paste_html(target_hwnd)).flatten() {
        Some(pasted) => pasted,
        None => send_control_key(VK_V, false),
    };
    if !sent {
        offer.withdraw(restore.as_ref());
        return false;
    }
    let restore = restore.take();
    let target = target_hwnd.0 as isize;
    std::thread::spawn(move || {
        let target_hwnd = HWND(target as *mut std::ffi::c_void);
        done(offer.finish(target_hwnd, restore.as_ref()));
    });
    true
}

pub fn undo_in_target(target_hwnd: HWND) -> bool {
    focus_target(target_hwnd) && send_control_key(VK_Z, false)
}

fn focus_target(target_hwnd: HWND) -> bool {
    if target_hwnd.0.is_null() {
        return false;
    }
    unsafe {
        if GetForegroundWindow() == target_hwnd {
            return true;
        }
        if !SetForegroundWindow(target_hwnd).as_bool() {
            return false;
        }
        // Word can take a while to come forward with a large document.
        let deadline = Instant::now() + Duration::from_millis(500);
        while GetForegroundWindow() != target_hwnd {
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(4));
        }
        true
    }
}

/// The clipboard owner for results being pasted: a message-only window on
/// its own thread, which hands over the data when the editor asks for it.
mod paste_owner {
    use super::*;

    struct Offer {
        formats: Vec<(u32, Vec<u8>)>,
        target_process: u32,
        reads: u32,
        last_read: Option<Instant>,
    }

    /// None once another clipboard write replaced the offer.
    static OFFER: Mutex<Option<Offer>> = Mutex::new(None);
    static READ: Condvar = Condvar::new();

    /// The editor usually asks within milliseconds; a busy one may need
    /// longer. Without a request by then, the paste did not happen.
    const FIRST_READ: Duration = Duration::from_secs(3);
    /// An editor reads one format after another; it is done once it has
    /// been quiet this long.
    const QUIET: Duration = Duration::from_millis(250);

    fn window() -> Option<HWND> {
        static WINDOW: OnceLock<Option<isize>> = OnceLock::new();
        WINDOW
            .get_or_init(|| {
                let (sender, receiver) = std::sync::mpsc::channel();
                std::thread::spawn(move || unsafe {
                    let instance = GetModuleHandleW(PCWSTR::null()).ok();
                    let class = WNDCLASSW {
                        lpfnWndProc: Some(window_proc),
                        hInstance: instance.map(Into::into).unwrap_or_default(),
                        lpszClassName: w!("RefinedPasteOwner"),
                        ..Default::default()
                    };
                    RegisterClassW(&class);
                    let window = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        w!("RefinedPasteOwner"),
                        PCWSTR::null(),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        class.hInstance.into(),
                        None,
                    );
                    let _ = sender.send(window.as_ref().ok().map(|window| window.0 as isize));
                    if window.is_ok() {
                        let mut message = MSG::default();
                        while GetMessageW(&mut message, None, 0, 0).as_bool() {
                            DispatchMessageW(&message);
                        }
                    }
                });
                receiver.recv().ok().flatten()
            })
            .map(|window| HWND(window as *mut std::ffi::c_void))
    }

    unsafe extern "system" fn window_proc(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match message {
            // The clipboard is open by the app asking for the data.
            WM_RENDERFORMAT => {
                let format = wparam.0 as u32;
                let reader = process_of(GetOpenClipboardWindow().unwrap_or_default());
                let mut offer = OFFER.lock().unwrap();
                if let Some(offer) = offer.as_mut() {
                    if let Some((_, bytes)) = offer.formats.iter().find(|(f, _)| *f == format) {
                        set_clipboard_bytes(format, bytes);
                    }
                    // A clipboard manager reading along is not the paste.
                    if reader == 0 || reader == offer.target_process {
                        offer.reads += 1;
                        offer.last_read = Some(Instant::now());
                        READ.notify_all();
                    }
                }
                LRESULT(0)
            }
            // Refined is closing while it owns the clipboard.
            WM_RENDERALLFORMATS => {
                if OpenClipboard(Some(window)).is_ok() {
                    if GetClipboardOwner() == Ok(window) {
                        if let Some(offer) = OFFER.lock().unwrap().as_ref() {
                            for (format, bytes) in &offer.formats {
                                set_clipboard_bytes(*format, bytes);
                            }
                        }
                    }
                    let _ = CloseClipboard();
                }
                LRESULT(0)
            }
            WM_DESTROYCLIPBOARD => {
                *OFFER.lock().unwrap() = None;
                READ.notify_all();
                LRESULT(0)
            }
            _ => DefWindowProcW(window, message, wparam, lparam),
        }
    }

    pub struct Pending {
        window: HWND,
    }

    // The window handle is only passed back to clipboard functions.
    unsafe impl Send for Pending {}

    /// Puts the result on the clipboard without rendering it yet.
    pub fn offer(formats: Vec<(u32, Vec<u8>)>, target_process: u32) -> Option<Pending> {
        let window = window()?;
        unsafe {
            if !open_clipboard(Some(window)) {
                return None;
            }
            // Emptying it sends WM_DESTROYCLIPBOARD to a previous offer.
            let emptied = EmptyClipboard().is_ok();
            if emptied {
                *OFFER.lock().unwrap() = Some(Offer {
                    formats: formats.clone(),
                    target_process,
                    reads: 0,
                    last_read: None,
                });
                for (format, _) in &formats {
                    let _ = SetClipboardData(*format, None);
                }
                mark_private();
            }
            let _ = CloseClipboard();
            emptied.then_some(Pending { window })
        }
    }

    impl Pending {
        /// The paste was not sent: the saved clipboard returns at once.
        pub fn withdraw(self, restore: Option<&ClipboardSnapshot>) {
            self.settle(restore);
        }

        /// Waits until the editor has read the result, then puts `restore`
        /// back. Returns whether the editor read it.
        pub fn finish(self, target_hwnd: HWND, restore: Option<&ClipboardSnapshot>) -> bool {
            let started = Instant::now();
            let mut offer = OFFER.lock().unwrap();
            loop {
                let Some(current) = offer.as_ref() else {
                    // Something else was copied meanwhile; leave it.
                    return true;
                };
                let quiet_since = match current.last_read {
                    Some(last) => last,
                    None if started.elapsed() >= FIRST_READ => {
                        // No paste happened: the result stays for Ctrl+V,
                        // readable by any app from now on.
                        offer.as_mut().unwrap().target_process = 0;
                        return false;
                    }
                    None => started,
                };
                let budget = if current.last_read.is_some() { QUIET } else { FIRST_READ };
                let waited = quiet_since.elapsed();
                if current.last_read.is_some() && waited >= QUIET {
                    drop(offer);
                    // Returns once the editor is back in its message loop,
                    // that is, done handling the paste.
                    unsafe {
                        SendMessageTimeoutW(
                            target_hwnd,
                            WM_NULL,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG,
                            2000,
                            None,
                        );
                    }
                    offer = OFFER.lock().unwrap();
                    if offer.as_ref().is_some_and(|current| {
                        current.last_read.is_some_and(|last| last.elapsed() >= QUIET)
                    }) {
                        drop(offer);
                        self.settle(restore);
                        return true;
                    }
                    continue;
                }
                offer = READ.wait_timeout(offer, budget.saturating_sub(waited)).unwrap().0;
            }
        }

        /// Replaces the offer with `restore`, unless something else took
        /// the clipboard meanwhile. Without a snapshot the result stays.
        fn settle(self, restore: Option<&ClipboardSnapshot>) {
            let Some(restore) = restore else { return };
            if unsafe { GetClipboardOwner() } == Ok(self.window) {
                restore.restore(Some(self.window));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The clipboard is shared, and tests run in parallel.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn read_text_as_other_app() -> Option<String> {
        std::thread::spawn(get_clipboard_text).join().unwrap()
    }

    #[test]
    fn paste_restores_the_saved_clipboard_only_after_the_editor_read_the_result() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(set_clipboard_text("before"));
        let snapshot = ClipboardSnapshot::take();
        assert!(set_clipboard_text("selection copied by Ctrl+C"));

        let own_process = std::process::id();
        let offer = paste_owner::offer(refinement_formats("the **result**"), own_process).unwrap();
        let waiter = std::thread::spawn(move || {
            let started = Instant::now();
            let read = offer.finish(HWND(std::ptr::null_mut()), snapshot.as_ref());
            (read, started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(400));
        // The editor pastes: it sees the result, rendered on request.
        assert_eq!(read_text_as_other_app().as_deref(), Some("the result"));
        let (read, waited) = waiter.join().unwrap();
        assert!(read);
        assert!(waited >= Duration::from_millis(400 + 250), "{waited:?}");
        assert_eq!(get_clipboard_text().as_deref(), Some("before"));
    }

    #[test]
    fn an_unread_result_stays_on_the_clipboard() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot = {
            assert!(set_clipboard_text("old"));
            ClipboardSnapshot::take()
        };
        let offer = paste_owner::offer(refinement_formats("unread"), std::process::id()).unwrap();
        assert!(!offer.finish(HWND(std::ptr::null_mut()), snapshot.as_ref()));
        assert_eq!(get_clipboard_text().as_deref(), Some("unread"));
    }

    #[test]
    fn snapshot_keeps_binary_formats_whole() {
        let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let png = unsafe { RegisterClipboardFormatW(w!("PNG")) };
        let bytes = vec![0x89, b'P', 0, 0, 7, 0, 1];
        assert!(write_clipboard(&[(png, bytes.clone())], None, false));
        let snapshot = ClipboardSnapshot::take().unwrap();
        assert!(set_clipboard_text("replaced"));
        assert!(snapshot.restore(None));
        let restored = unsafe {
            assert!(open_clipboard(None));
            let restored = read_global(png);
            let _ = CloseClipboard();
            restored
        };
        assert_eq!(restored.as_deref().map(|r| &r[..bytes.len()]), Some(&bytes[..]));
    }
}
