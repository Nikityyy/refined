//! Contextual HUD: Action palette, inline custom prompt, processing state, and diff viewer.

use crate::actions::{standard_languages, ActionItem};
use crate::diff::{compute_diff, DiffChunk, DiffStats};
use crate::groq::{complete_action, GroqConfig};
use crate::history::HistoryEntry;
use crate::store::AppSettings;
use crate::theme::{icons, kbd_button, render_diff_view, SpectrumTheme};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Key, Pos2, RichText, Sense, Stroke, Ui, Vec2,
};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

/// Global input state, so the palette can close on a click or Esc in
/// another app while it does not have focus.
#[cfg(windows)]
mod input {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VIRTUAL_KEY, VK_ESCAPE, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect};

    fn key_down(key: VIRTUAL_KEY) -> bool {
        unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
    }

    pub fn escape_down() -> bool {
        key_down(VK_ESCAPE)
    }

    pub fn left_button_down() -> bool {
        key_down(VK_LBUTTON)
    }

    pub fn mouse_button_down() -> bool {
        [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].into_iter().any(key_down)
    }

    pub fn pointer_over(window: isize, _rect: Option<eframe::egui::Rect>, _scale: f32) -> bool {
        let mut point = POINT::default();
        let mut rect = RECT::default();
        let hwnd = HWND(window as *mut std::ffi::c_void);
        (unsafe { GetCursorPos(&mut point).is_ok() && GetWindowRect(hwnd, &mut rect).is_ok() })
            && (rect.left..rect.right).contains(&point.x)
            && (rect.top..rect.bottom).contains(&point.y)
    }

    /// Work area (left, top, right, bottom) of the monitor at a point.
    pub fn work_area(x: i32, y: i32) -> Option<(i32, i32, i32, i32)> {
        unsafe {
            let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
            if hmon.0.is_null() {
                return None;
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(hmon, &mut mi).as_bool().then_some((
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            ))
        }
    }

    /// Readies the palette window for use without hiding it: cloaked by
    /// the window manager, off screen, and with Windows 11 rounded corners
    /// and no open animation. eframe delays repaints of hidden windows by
    /// up to 100 ms, so the palette stays visible to eframe and is only
    /// cloaked between uses. Returns its native handle, or 0 until it exists.
    pub fn park() -> isize {
        use windows::core::{w, PCWSTR};
        use windows::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED,
            DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        };
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, ShowWindow, SW_SHOWNOACTIVATE};

        let Ok(hwnd) = (unsafe { FindWindowW(PCWSTR::null(), w!("Refined HUD")) }) else {
            return 0;
        };
        let disable_transitions: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                std::ptr::from_ref(&disable_transitions).cast(),
                std::mem::size_of_val(&disable_transitions) as u32,
            );
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&DWMWCP_ROUND).cast(),
                std::mem::size_of_val(&DWMWCP_ROUND) as u32,
            );
        }
        conceal(hwnd.0 as isize, 0);
        let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        hwnd.0 as isize
    }

    fn cloak(window: HWND, cloaked: bool) {
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
        let cloak = i32::from(cloaked);
        unsafe {
            let _ = DwmSetWindowAttribute(
                window,
                DWMWA_CLOAK,
                std::ptr::from_ref(&cloak).cast(),
                std::mem::size_of_val(&cloak) as u32,
            );
        }
    }

    /// Uncloaks the parked palette, which is still off screen.
    pub fn reveal(window: isize) {
        cloak(HWND(window as *mut std::ffi::c_void), false);
    }

    /// Hides the palette and gives the keyboard back to `focus_to` if the
    /// palette had it. Returns false when the window is not parked.
    pub fn conceal(window: isize, focus_to: isize) -> bool {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsWindow, SetForegroundWindow, SetWindowPos, SWP_NOACTIVATE,
            SWP_NOSIZE, SWP_NOZORDER,
        };
        if window == 0 {
            return false;
        }
        let hwnd = HWND(window as *mut std::ffi::c_void);
        let target = HWND(focus_to as *mut std::ffi::c_void);
        unsafe {
            if GetForegroundWindow() == hwnd && focus_to != 0 && IsWindow(Some(target)).as_bool() {
                let _ = SetForegroundWindow(target);
            }
            cloak(hwnd, true);
            // Off screen too, so the cloaked window can never take a click.
            let _ = SetWindowPos(
                hwnd,
                None,
                -32000,
                -32000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        true
    }
}

#[cfg(target_os = "linux")]
mod input {
    use crate::x11;

    pub fn escape_down() -> bool {
        x11::key_down(x11::XK_ESCAPE)
    }

    pub fn left_button_down() -> bool {
        mouse_button_down()
    }

    pub fn mouse_button_down() -> bool {
        x11::pointer().is_some_and(|(_, _, down)| down)
    }

    /// `rect` is the palette's outer rectangle in points.
    pub fn pointer_over(_window: isize, rect: Option<eframe::egui::Rect>, scale: f32) -> bool {
        let Some((x, y, _)) = x11::pointer() else { return false };
        rect.is_some_and(|rect| rect.contains(eframe::egui::pos2(x as f32 / scale, y as f32 / scale)))
    }

    pub fn work_area(_x: i32, _y: i32) -> Option<(i32, i32, i32, i32)> {
        x11::screen_size().map(|(width, height)| (0, 0, width, height))
    }

    /// X11 has no cloaking, so the palette window is hidden between uses.
    pub fn park() -> isize {
        0
    }

    pub fn reveal(_window: isize) {}

    pub fn conceal(_window: isize, _focus_to: isize) -> bool {
        false
    }
}

pub const WIDTH: f32 = 480.0;
/// The "Copied text" card above the actions, including its spacing. Only
/// the first, still hidden frame uses this estimate; see `fit_height`.
const SOURCE_CARD_HEIGHT: f32 = 62.0;
/// Where the text comes from, the number of actions, the custom language
/// field, and an error message: what the palette's height depends on.
type LayoutKey = (Source, usize, bool, bool);

/// More actions than this scroll, with half of the next row in view.
const VISIBLE_ACTIONS: f32 = 9.0;

pub fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("refined_hud")
}

/// Messages from the shortcut listener to the palette.
pub enum HotkeyEvent {
    Open(crate::hotkey::TriggerPayload),
    /// A slow app answered the copy after the palette opened.
    SelectionFound(String),
    /// The check finished without finding a selection.
    SelectionChecked,
}

/// An action picked while the selection check was still running.
struct QueuedRun {
    action: ActionItem,
    user_override: Option<String>,
    config: GroqConfig,
    language: String,
}

/// Where the text being refined came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Highlighted text, replaced in place.
    Selection,
    /// Text copied earlier, used when nothing is highlighted. The result
    /// is pasted at the cursor or copied, depending on Settings.
    Clipboard,
    /// Neither: nothing highlighted and no text on the clipboard.
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HudState {
    SelectingAction,
    RewriteAsInput {
        action_idx: usize,
    },
    Processing {
        action_name: String,
        started: std::time::Instant,
    },
    DiffView {
        original_text: String,
        refined_text: String,
        diff_chunks: Vec<DiffChunk>,
        stats: DiffStats,
        action_name: String,
        model: String,
        duration_ms: u128,
        applied: bool,
        copied: bool,
    },
}

pub enum HudWorkerMsg {
    Success {
        refined_text: String,
        diff_chunks: Vec<DiffChunk>,
        stats: DiffStats,
        action_name: String,
        action_id: String,
        model: String,
        duration_ms: u128,
        language: String,
    },
    Error(String),
}

pub struct Hud {
    pub is_visible: bool,
    pub presented: bool,
    pub state: HudState,
    pub original_text: String,
    pub source: Source,
    /// Paste a result made from copied text at the cursor (Settings).
    pub paste_copied: bool,
    /// The palette opened before the selection check finished; see
    /// [`HotkeyEvent::SelectionFound`].
    detecting: bool,
    queued_run: Option<QueuedRun>,
    /// The clipboard before the shortcut's copy; see [`Self::close`].
    snapshot: Option<crate::clipboard::ClipboardSnapshot>,
    /// Whether the editor read the pasted result.
    paste_rx: Option<Receiver<bool>>,
    /// Window height that fits the content without empty space or a
    /// needless scroll bar, measured in the last frame. Font metrics differ
    /// between systems, so an estimate is either too short or too tall.
    fit_height: Option<f32>,
    /// The palette's fitted height, the most the diff may take.
    palette_height: Option<f32>,
    /// Fitted palette heights by layout, so a reopened palette starts at
    /// its size: resizing the still hidden window costs a frame, and eframe
    /// draws hidden windows at most every 100 ms.
    measured: Vec<(LayoutKey, f32)>,
    /// Whether the window is on screen, so hiding it happens once.
    window_shown: bool,
    /// Whether `input::park` ran.
    parked: bool,
    /// Frames drawn while the window was still hidden.
    hidden_frames: u8,
    pub target_hwnd: isize,
    pub selected_index: usize,
    pub custom_rewrite_input: String,
    pub error_message: Option<String>,
    pub position: Pos2,
    worker_rx: Option<Receiver<HudWorkerMsg>>,
    seen_focus: bool,
    window_handle: isize,
    dragging: bool,
    outside_input_down: bool,
    focus_requested: bool,
    awaiting_paste_blur: bool,
    focus_rewrite: bool,
    /// Demo mode: do not auto-dismiss on focus loss (so the UI can be inspected).
    pub demo_sticky: bool,
}

/// The native handle of the window the selection came from.
#[cfg(windows)]
fn target(handle: isize) -> windows::Win32::Foundation::HWND {
    windows::Win32::Foundation::HWND(handle as *mut std::ffi::c_void)
}

#[cfg(not(windows))]
fn target(handle: isize) -> isize {
    handle
}

/// The effective output language for a run: the custom language whenever the
/// "Custom..." entry is selected, otherwise the selected standard language.
fn resolved_language<'a>(selected: &'a str, custom: &'a str) -> &'a str {
    if selected == "custom" {
        custom
    } else {
        selected
    }
}

/// Places the HUD next to the cursor, inside the monitor's work area.
pub fn compute_clamped_hud_pos(cursor_x: i32, cursor_y: i32, width: f32, height: f32) -> Pos2 {
    let (min_x, min_y, max_x, max_y) =
        input::work_area(cursor_x, cursor_y).unwrap_or((0, 0, 1920, 1080));

    let desired_x = (cursor_x - 20) as f32;
    let desired_y = (cursor_y + 15) as f32;

    let clamped_x = desired_x.clamp(
        (min_x + 12) as f32,
        ((max_x - 12) as f32 - width).max((min_x + 12) as f32),
    );
    let clamped_y = desired_y.clamp(
        (min_y + 12) as f32,
        ((max_y - 12) as f32 - height).max((min_y + 12) as f32),
    );

    Pos2::new(clamped_x, clamped_y)
}

impl Hud {
    pub fn new() -> Self {
        Self {
            is_visible: false,
            presented: false,
            state: HudState::SelectingAction,
            original_text: String::new(),
            source: Source::Selection,
            paste_copied: true,
            fit_height: None,
            palette_height: None,
            measured: Vec::new(),
            window_shown: false,
            parked: false,
            hidden_frames: 0,
            detecting: false,
            queued_run: None,
            snapshot: None,
            paste_rx: None,
            target_hwnd: 0,
            selected_index: 0,
            custom_rewrite_input: String::new(),
            error_message: None,
            position: Pos2::new(200.0, 200.0),
            worker_rx: None,
            seen_focus: false,
            window_handle: 0,
            dragging: false,
            outside_input_down: false,
            focus_requested: false,
            awaiting_paste_blur: false,
            focus_rewrite: false,
            demo_sticky: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &mut self,
        text: String,
        source: Source,
        detecting: bool,
        x: i32,
        y: i32,
        target_hwnd: isize,
        snapshot: Option<crate::clipboard::ClipboardSnapshot>,
    ) {
        // Pressing the shortcut again while the palette is open: the first
        // snapshot still holds the clipboard from before either copy.
        if !self.is_visible || self.snapshot.is_none() {
            self.snapshot = snapshot;
        }
        // Invalidate any in-flight run from a previous HUD session.
        self.worker_rx = None;
        self.paste_rx = None;
        self.original_text = text;
        self.source = source;
        self.detecting = detecting;
        self.queued_run = None;
        self.fit_height = None;
        self.palette_height = None;
        self.hidden_frames = 0;
        self.target_hwnd = target_hwnd;
        self.is_visible = true;
        self.presented = false;
        self.state = HudState::SelectingAction;
        self.selected_index = 0;
        self.custom_rewrite_input.clear();
        self.error_message = None;
        self.seen_focus = false;
        self.dragging = false;
        self.outside_input_down = input::escape_down() || input::mouse_button_down();
        self.focus_requested = false;
        self.awaiting_paste_blur = false;
        // Reserve room for the expanded palette and an inline error.
        self.position = compute_clamped_hud_pos(x, y, WIDTH, 530.0);
    }

    /// Also puts back the clipboard the shortcut's copy replaced, unless the
    /// result was pasted (its paste restores it) or copied on purpose.
    pub fn close(&mut self) {
        if let Some(snapshot) = self.snapshot.take() {
            snapshot.restore_if_copied_by(target(self.target_hwnd));
        }
        self.is_visible = false;
        self.presented = false;
        self.state = HudState::SelectingAction;
        self.error_message = None;
        self.original_text = String::new();
        self.custom_rewrite_input = String::new();
        // Invalidate any in-flight worker so its completion is dropped.
        self.worker_rx = None;
        self.detecting = false;
        self.queued_run = None;
    }

    /// Applies the result of the selection check. A late selection replaces
    /// the copied text, and an action picked meanwhile starts now.
    pub fn resolve_selection(&mut self, ctx: &egui::Context, selection: Option<String>) {
        if !self.is_visible || !std::mem::take(&mut self.detecting) {
            return;
        }
        if let Some(text) = selection {
            self.original_text = text;
            self.source = Source::Selection;
        }
        if let Some(run) = self.queued_run.take() {
            self.trigger_action(ctx, &run.action, run.user_override.as_deref(), &run.config, &run.language);
        }
        ctx.request_repaint_of(viewport_id());
    }

    /// Prepares the window once it exists; see `input::park`.
    pub fn park(&mut self, ctx: &egui::Context) {
        if !self.parked {
            self.parked = true;
            self.window_handle = input::park();
            ctx.request_repaint();
        }
    }

    pub fn present(&mut self, ctx: &egui::Context) {
        self.presented = true;
        self.window_shown = true;
        self.focus_requested = true;
        if self.window_handle != 0 {
            // Uncloaked and drawn off screen already.
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(self.position));
        } else {
            // The window was created hidden so its position and first frame
            // could be ready before it appears.
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            // X11 window managers ignore the stacking request made while the
            // window was still unmapped, so the editor would cover the diff.
            #[cfg(not(windows))]
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnTop,
            ));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Whether the palette window stays visible to eframe between uses.
    pub fn parked(&self) -> bool {
        self.window_handle != 0
    }

    /// Hides the palette window; it stays alive for the next use.
    pub fn close_window(&mut self, ctx: &egui::Context) {
        self.close();
        if std::mem::take(&mut self.window_shown) {
            if !input::conceal(self.window_handle, self.target_hwnd) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
            // The root's logic learns that the palette closed.
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }

    fn pointer_over_window(&self, ui: &Ui) -> bool {
        let rect = ui.input(|i| i.viewport().outer_rect);
        input::pointer_over(self.window_handle, rect, ui.ctx().pixels_per_point())
    }

    pub fn dismiss_requested(&mut self, ui: &Ui) -> bool {
        if ui.input(|i| i.viewport().close_requested()) {
            return true;
        }
        if self.demo_sticky {
            return false;
        }
        if self.dragging {
            if input::left_button_down() {
                ui.ctx().request_repaint_after(Duration::from_millis(24));
                return false;
            }
            self.dragging = false;
            self.seen_focus = false;
        }
        let mouse_down = input::mouse_button_down();
        let click_inside = mouse_down && self.pointer_over_window(ui);
        let input_down = input::escape_down() || (mouse_down && !click_inside);
        let pressed = input_down && !self.outside_input_down;
        self.outside_input_down = input_down;
        if ui.input(|i| i.focused) {
            self.seen_focus = !self.awaiting_paste_blur;
            return false;
        }
        if click_inside {
            return false;
        }
        if std::mem::take(&mut self.awaiting_paste_blur) {
            self.seen_focus = false;
        }
        if !self.focus_requested {
            self.focus_requested = true;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        // The native paste intentionally transfers focus to the editor.
        // While the diff is unfocused, a subsequent click or Esc dismisses it.
        ui.ctx().request_repaint_after(Duration::from_millis(24));
        self.seen_focus || pressed
    }

    pub fn desired_height(&self, settings: &AppSettings) -> f32 {
        if let Some(fit) = self.fit_height {
            return fit.round();
        }
        let key = self.layout_key(settings);
        if let Some((_, height)) = self.measured.iter().find(|(k, _)| *k == key) {
            return height.round();
        }
        if self.source == Source::Nothing {
            return 200.0;
        }
        let action_rows = (settings.actions.len() as f32).min(VISIBLE_ACTIONS);
        (48.0 + action_rows * 37.0).max(274.0)
            + if settings.selected_language == "custom" { 32.0 } else { 0.0 }
            + if self.error_message.is_some() { 72.0 } else { 0.0 }
            + if self.source == Source::Clipboard { SOURCE_CARD_HEIGHT } else { 0.0 }
    }

    fn layout_key(&self, settings: &AppSettings) -> LayoutKey {
        (
            self.source,
            settings.actions.len(),
            settings.selected_language == "custom",
            self.error_message.is_some(),
        )
    }

    fn remember_height(&mut self, settings: &AppSettings, height: f32) {
        let key = self.layout_key(settings);
        self.measured.retain(|(k, _)| *k != key);
        self.measured.push((key, height));
    }

    /// The window is shown once its size fits the content, so it never
    /// visibly jumps from an estimate to the real size.
    pub fn ready_to_present(&mut self, window_height: f32, desired_height: f32) -> bool {
        self.hidden_frames = self.hidden_frames.saturating_add(1);
        // Windows may drop the frames a cloaked window draws, so revealing
        // it could show the previous use's last frame. It is uncloaked while
        // still off screen, draws there once more, and only then moves to
        // the cursor; see `present`.
        if self.window_handle != 0 && self.hidden_frames == 1 {
            input::reveal(self.window_handle);
            self.window_shown = true;
        }
        let drawn = self.window_handle == 0 || self.hidden_frames > 1;
        drawn && ((window_height - desired_height).abs() <= 1.0 || self.hidden_frames > 4)
    }

    /// Activates the action at `idx`: rewrite-as actions open the custom
    /// instruction input; everything else is triggered immediately.
    pub fn activate(
        &mut self,
        ctx: &egui::Context,
        actions: &[ActionItem],
        idx: usize,
        groq_config: &GroqConfig,
        language: &str,
    ) {
        self.selected_index = idx;
        if actions[idx].is_rewrite_as {
            self.focus_rewrite = true;
            self.state = HudState::RewriteAsInput { action_idx: idx };
        } else {
            self.trigger_action(ctx, &actions[idx], None, groq_config, language);
        }
    }

    pub fn trigger_action(
        &mut self,
        ctx: &egui::Context,
        action: &ActionItem,
        user_override: Option<&str>,
        groq_config: &GroqConfig,
        language: &str,
    ) {
        if self.detecting {
            // Wait for the selection check, so the result never lands on a
            // selection the palette did not know about.
            self.queued_run = Some(QueuedRun {
                action: action.clone(),
                user_override: user_override.map(str::to_owned),
                config: groq_config.clone(),
                language: language.to_owned(),
            });
            self.error_message = None;
            self.state = HudState::Processing {
                action_name: action.name.clone(),
                started: std::time::Instant::now(),
            };
            return;
        }
        let original = self.original_text.clone();
        let config = groq_config.clone();
        let lang = language.to_string();
        let (tx, rx) = channel();
        self.worker_rx = Some(rx);
        self.error_message = None;
        let ctx = ctx.clone();

        let mut instruction = action.prompt_instruction.clone();
        if action.is_rewrite_as {
            // An empty instruction makes the model guess a style and drift;
            // treat blank input as the documented default style.
            let custom = user_override
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("clear and professional");
            instruction = instruction.replace("{user_instruction}", custom);
        }

        let action_name = action.name.clone();
        let action_id = action.id.clone();
        self.state = HudState::Processing {
            action_name: action_name.clone(),
            started: std::time::Instant::now(),
        };
        std::thread::spawn(move || {
            let msg = match complete_action(&config, &instruction, &original, &lang) {
                Ok(resp) => {
                    let (diff_chunks, stats) = compute_diff(
                        &crate::rich_text::readable(&original),
                        &crate::rich_text::shown(&resp.text),
                    );
                    HudWorkerMsg::Success {
                        refined_text: resp.text,
                        diff_chunks,
                        stats,
                        action_name,
                        action_id,
                        model: resp.model,
                        duration_ms: resp.duration_ms,
                        language: lang,
                    }
                }
                Err(err) => HudWorkerMsg::Error(err),
            };
            if tx.send(msg).is_ok() {
                ctx.request_repaint_of(viewport_id());
            }
        });
    }

    pub fn poll_worker(
        &mut self,
        ctx: &egui::Context,
        on_save_history: &mut dyn FnMut(HistoryEntry),
    ) {
        // An editor that never read the result did not paste it; the result
        // stayed on the clipboard instead.
        if let Some(Ok(read)) = self.paste_rx.as_ref().map(Receiver::try_recv) {
            self.paste_rx = None;
            if let HudState::DiffView { applied, copied, .. } = &mut self.state {
                if !read {
                    *applied = false;
                    *copied = true;
                }
            }
        }
        let Some(rx) = &self.worker_rx else { return };
        let msg = match rx.try_recv() {
            Ok(msg) => msg,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                HudWorkerMsg::Error("Refinement ended unexpectedly. Try again.".into())
            }
        };
        self.worker_rx = None;
        match msg {
            HudWorkerMsg::Success {
                refined_text,
                diff_chunks,
                stats,
                action_name,
                action_id,
                model,
                duration_ms,
                language,
            } => {
                let changed = self.original_text != refined_text;
                let from_clipboard = self.source == Source::Clipboard;
                // A selection is replaced only when the text changed. Text
                // from the clipboard is pasted at the cursor even unchanged,
                // since the document does not contain it yet.
                let paste = if from_clipboard { self.paste_copied } else { changed };
                let (paste_tx, paste_rx) = channel();
                let wake = ctx.clone();
                let applied = paste
                    && crate::clipboard::replace_selection_in_target(
                        target(self.target_hwnd),
                        &refined_text,
                        &mut self.snapshot,
                        Box::new(move |read| {
                            if paste_tx.send(read).is_ok() {
                                wake.request_repaint_of(viewport_id());
                            }
                        }),
                    );
                if applied {
                    self.paste_rx = Some(paste_rx);
                }
                // Otherwise the result takes the copied text's place on the
                // clipboard, ready for Ctrl+V.
                let copied = !applied
                    && from_clipboard
                    && crate::clipboard::copy_refinement(&refined_text);
                if copied {
                    self.snapshot = None;
                } else if !applied {
                    // Nothing goes to the clipboard, so the copy made for the
                    // capture need not wait for the palette to close.
                    if let Some(snapshot) = self.snapshot.take() {
                        snapshot.restore_if_copied_by(target(self.target_hwnd));
                    }
                }
                if applied && self.target_hwnd != 0 {
                    self.awaiting_paste_blur = true;
                    self.focus_requested = true;
                    self.seen_focus = false;
                }
                on_save_history(HistoryEntry::new(
                    action_id,
                    action_name.clone(),
                    self.original_text.clone(),
                    refined_text.clone(),
                    &diff_chunks,
                    stats.clone(),
                    model.clone(),
                    duration_ms,
                    language,
                ));
                self.state = HudState::DiffView {
                    original_text: self.original_text.clone(),
                    refined_text,
                    diff_chunks,
                    stats,
                    action_name,
                    model,
                    duration_ms,
                    applied,
                    copied,
                };
            }
            HudWorkerMsg::Error(err) => {
                self.error_message = Some(err);
                self.state = HudState::SelectingAction;
            }
        }
        ctx.request_repaint();
    }

    /// Renders the action list rows; returns the index of a row that was
    /// clicked so the caller can activate it. Minimal single-line rows:
    /// fixed-slot icon, 14px name, keycap on the right; the description is
    /// available on hover so the palette stays visually quiet.
    pub fn render_action_list(
        &mut self,
        ui: &mut Ui,
        actions: &[ActionItem],
        theme: &SpectrumTheme,
        follow_selection: bool,
    ) -> Option<usize> {
        let mut clicked_idx = None;
        let row_h = 32.0;
        let width = ui.available_width();

        for (idx, action) in actions.iter().enumerate() {
            let is_selected = idx == self.selected_index;
            let (rect, response) = ui.allocate_exact_size(Vec2::new(width, row_h), Sense::click());
            if response.clicked() {
                clicked_idx = Some(idx);
            }
            if follow_selection && is_selected {
                response.scroll_to_me(None);
            }

            // Spectrum selection is a quiet fill, never an accent outline.
            let bg = if is_selected || response.hovered() {
                theme.surface_hover
            } else {
                Color32::TRANSPARENT
            };
            ui.painter().rect_filled(rect, CornerRadius::same(4), bg);

            let pad = 10.0;

            // Icon in a fixed slot so every glyph optically aligns.
            let icon_galley = ui.painter().layout(
                action.icon.clone(),
                FontId::proportional(16.0),
                if is_selected {
                    theme.accent_visual
                } else {
                    theme.text_secondary
                },
                f32::INFINITY,
            );
            let icon_cx = rect.left() + pad + 10.0;
            ui.painter().galley(
                Pos2::new(
                    icon_cx - icon_galley.size().x / 2.0,
                    rect.center().y - icon_galley.size().y / 2.0,
                ),
                icon_galley,
                Color32::WHITE,
            );

            let name_galley = ui.painter().layout(
                action.name.clone(),
                FontId::proportional(14.0),
                theme.text_primary,
                f32::INFINITY,
            );
            ui.painter().galley(
                Pos2::new(
                    rect.left() + pad + 20.0 + 8.0,
                    rect.center().y - name_galley.size().y / 2.0,
                ),
                name_galley,
                Color32::WHITE,
            );

            // Keycap on the right edge.
            if !action.shortcut.is_empty() {
                let cap_galley = ui.painter().layout(
                    action.shortcut.clone(),
                    FontId::proportional(12.0),
                    theme.text_secondary,
                    f32::INFINITY,
                );
                let cap_w = cap_galley.size().x + 10.0;
                let cap_h = cap_galley.size().y + 4.0;
                let cap_rect = egui::Rect::from_min_size(
                    Pos2::new(rect.right() - pad - cap_w, rect.center().y - cap_h / 2.0),
                    Vec2::new(cap_w, cap_h),
                );
                ui.painter()
                    .rect_filled(cap_rect, CornerRadius::same(4), theme.surface_subtle);
                // The fill alone can alias the selected row's fill; the chip
                // needs its own outline to stay a chip.
                ui.painter().rect_stroke(
                    cap_rect,
                    CornerRadius::same(4),
                    Stroke::new(1.0, theme.border),
                    egui::StrokeKind::Outside,
                );
                ui.painter().galley(
                    Pos2::new(
                        cap_rect.center().x - cap_galley.size().x / 2.0,
                        cap_rect.center().y - cap_galley.size().y / 2.0,
                    ),
                    cap_galley,
                    Color32::WHITE,
                );
            }

            response.on_hover_text(&action.description);
            ui.add_space(2.0);
        }
        clicked_idx
    }

    pub fn render_ui(
        &mut self,
        ui: &mut Ui,
        settings: &mut AppSettings,
        theme: &SpectrumTheme,
        on_open_studio: &mut dyn FnMut(),
    ) {
        let actions = &settings.actions;
        let groq_config = &settings.groq;
        let selected_language = &mut settings.selected_language;
        let custom_language = &mut settings.custom_language;
        let ctx = ui.ctx().clone();

        // Global Esc to close HUD. Inside the rewrite-as input Esc means
        // "back to the action list" first (the button row says so); a
        // second Esc then closes the HUD as everywhere else.
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if matches!(self.state, HudState::RewriteAsInput { .. }) {
                self.state = HudState::SelectingAction;
                return;
            }
            self.close();
            return;
        }

        // Quiet header: brand left; language, Studio, close as icon-only
        // controls right. No word count, no separator - the palette stays
        // minimal; the diff screen already shows the word delta.
        let header = ui.horizontal(|ui| {
            ui.label(
                RichText::new("Refined")
                    .font(FontId::proportional(14.0))
                    .color(theme.text_primary)
                    .strong(),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(icons::CLOSE)
                                .font(FontId::proportional(14.0))
                                .color(theme.text_secondary),
                        )
                        // Quiet icon button: it must read as text, not as a
                        // heavy bordered chip against the quiet palette.
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE),
                    )
                    .on_hover_text("Close (Esc)")
                    .clicked()
                {
                    self.close();
                }

                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(icons::SETTINGS)
                                .font(FontId::proportional(14.0))
                                .color(theme.text_secondary),
                        )
                        .fill(Color32::TRANSPARENT)
                        .stroke(Stroke::NONE),
                    )
                    .on_hover_text("Open Studio")
                    .clicked()
                {
                    on_open_studio();
                    self.close();
                }

                let lang_label = standard_languages()
                    .iter()
                    .find(|l| l.code == *selected_language)
                    .map(|l| l.label.clone())
                    .unwrap_or_else(|| selected_language.clone());

                // The same quiet icon button as the two beside it, so the
                // globe lines up with them; a dropdown draws its label lower.
                let mut picker = egui::text::LayoutJob::default();
                for (glyph, size) in [(icons::WORLD, 14.0), (" ", 6.0), (icons::CHEVRON_DOWN, 10.0)] {
                    picker.append(
                        glyph,
                        0.0,
                        egui::TextFormat {
                            font_id: FontId::proportional(size),
                            color: theme.text_secondary,
                            valign: egui::Align::Center,
                            ..Default::default()
                        },
                    );
                }
                let response = ui
                    .add(egui::Button::new(picker).fill(Color32::TRANSPARENT).stroke(Stroke::NONE))
                    .on_hover_text(format!("Language: {lang_label}"));
                egui::Popup::menu(&response).show(|ui| {
                    for lang in standard_languages() {
                        if ui
                            .selectable_label(*selected_language == lang.code, &lang.label)
                            .clicked()
                        {
                            *selected_language = lang.code.clone();
                        }
                    }
                });
                response.rect.left()
            })
            .inner
        });

        let row = header.response.rect;
        let drag_area = egui::Rect::from_min_max(
            row.min,
            Pos2::new((header.inner - 4.0).max(row.left()), row.bottom()),
        );
        let drag = ui
            .interact(
                drag_area,
                ui.scope_id().with("hud_header_drag"),
                Sense::drag(),
            )
            .on_hover_cursor(egui::CursorIcon::Grab);
        if drag.drag_started_by(egui::PointerButton::Primary) {
            self.dragging = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }

        if *selected_language == "custom" && !matches!(self.state, HudState::DiffView { .. }) {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Language:")
                        .font(FontId::proportional(12.0))
                        .color(theme.text_secondary),
                );
                ui.text_edit_singleline(custom_language);
            });
        }

        ui.add_space(8.0);

        // Error message alert if present
        if let Some(ref err) = self.error_message {
            ui.scope(|ui| {
                egui::Frame::new()
                    .fill(theme.diff_del_bg)
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("{} {}", icons::WARNING, err))
                                .color(theme.diff_del_text)
                                .font(FontId::proportional(12.0)),
                        );
                    });
            });
            ui.add_space(6.0);
        }

        let should_close = std::cell::Cell::new(false);
        let copied_now = std::cell::Cell::new(false);
        let mut fit = None;
        let window = ctx.content_rect().height();

        if self.source == Source::Nothing {
            let combo = format!("{}+{}", settings.hotkey.modifier, settings.hotkey.key);
            ui.vertical_centered(|ui| {
                ui.add_space(14.0);
                ui.label(
                    RichText::new("Nothing to refine")
                        .font(FontId::proportional(16.0))
                        .color(theme.text_primary)
                        .strong(),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "Select text, or copy some text, then press {combo} again."
                    ))
                    .font(FontId::proportional(12.0))
                    .color(theme.text_secondary),
                );
                ui.label(
                    RichText::new("Images and files on the clipboard are left alone.")
                        .font(FontId::proportional(12.0))
                        .color(theme.text_tertiary),
                );
                ui.add_space(14.0);
                if kbd_button(ui, None, "Close", Some("Esc"), true, theme).clicked() {
                    should_close.set(true);
                }
            });
            // The frame around this UI adds its 12 px margin below.
            let fit = ui.min_rect().bottom() + 12.0;
            self.fit_height = Some(fit);
            self.remember_height(settings, fit);
            if should_close.get() {
                self.close();
            }
            return;
        }

        if self.source == Source::Clipboard
            && !matches!(self.state, HudState::DiffView { .. })
        {
            let preview = crate::rich_text::readable(&self.original_text);
            let preview = preview.split_whitespace().collect::<Vec<_>>().join(" ");
            let words = preview.split(' ').filter(|w| !w.is_empty()).count();
            egui::Frame::new()
                .fill(theme.surface_subtle)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(icons::COPY)
                                .font(FontId::proportional(12.0))
                                .color(theme.accent),
                        );
                        ui.label(
                            RichText::new(if self.paste_copied {
                                "Using copied text · result pastes at your cursor"
                            } else {
                                "Using copied text · result goes to your clipboard"
                            })
                                .font(FontId::proportional(12.0))
                                .color(theme.text_primary)
                                .strong(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let unit = if words == 1 { "word" } else { "words" };
                            ui.label(
                                RichText::new(format!("{words} {unit}"))
                                    .font(FontId::proportional(12.0))
                                    .color(theme.text_secondary),
                            );
                        });
                    });
                    ui.add(
                        egui::Label::new(
                            RichText::new(preview)
                                .font(FontId::proportional(12.0))
                                .color(theme.text_secondary),
                        )
                        .truncate(),
                    );
                });
            ui.add_space(8.0);
        }

        match &self.state {
            HudState::SelectingAction => {
                let previous_index = self.selected_index;
                let action_count = actions.len();
                if action_count == 0 {
                    ui.label("Add an action in Refined Studio.");
                    return;
                }
                self.selected_index = self.selected_index.min(action_count - 1);
                let shortcuts = !ctx.egui_wants_keyboard_input() && !egui::Popup::is_any_open(&ctx);
                if shortcuts && ctx.input(|i| i.key_pressed(Key::ArrowDown)) {
                    self.selected_index = (self.selected_index + 1) % action_count;
                }
                if shortcuts && ctx.input(|i| i.key_pressed(Key::ArrowUp)) {
                    self.selected_index = (self.selected_index + action_count - 1) % action_count;
                }

                // Number shortcuts (1-9)
                for (idx, action) in actions.iter().enumerate() {
                    let key_opt = match action.shortcut.as_str() {
                        "1" => Some(Key::Num1),
                        "2" => Some(Key::Num2),
                        "3" => Some(Key::Num3),
                        "4" => Some(Key::Num4),
                        "5" => Some(Key::Num5),
                        "6" => Some(Key::Num6),
                        "7" => Some(Key::Num7),
                        "8" => Some(Key::Num8),
                        "9" => Some(Key::Num9),
                        _ => None,
                    };
                    if let Some(k) = key_opt {
                        if shortcuts && ctx.input(|i| i.modifiers.is_none() && i.key_pressed(k)) {
                            let lang = resolved_language(selected_language, custom_language);
                            self.activate(&ctx, actions, idx, groq_config, lang);
                            return;
                        }
                    }
                }

                if shortcuts && ctx.input(|i| i.key_pressed(Key::Enter)) {
                    let lang = resolved_language(selected_language, custom_language);
                    self.activate(&ctx, actions, self.selected_index, groq_config, lang);
                    return;
                }

                // Render action items list in a scrollable container so
                // every row stays reachable even with many custom actions.
                let list = egui::ScrollArea::vertical()
                    .max_height(ui.available_height())
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if let Some(idx) = self.render_action_list(
                            ui,
                            actions,
                            theme,
                            previous_index != self.selected_index,
                        ) {
                            let lang = resolved_language(selected_language, custom_language);
                            self.activate(&ctx, actions, idx, groq_config, lang);
                        }
                    });
                let rows = action_count as f32;
                let pitch = list.content_size.y / rows;
                let wanted = list.content_size.y.min((VISIBLE_ACTIONS + 0.5) * pitch);
                // The window minus the list's current share, plus all of it.
                fit = Some(window - list.inner_rect.height() + wanted);
            }
            HudState::RewriteAsInput { action_idx } => {
                let Some(action) = actions.get(*action_idx) else {
                    self.state = HudState::SelectingAction;
                    return;
                };
                let lang = resolved_language(selected_language, custom_language);
                ui.label(
                    RichText::new(format!("{} {}", icons::EDIT, action.name))
                        .font(FontId::proportional(14.0))
                        .color(theme.accent)
                        .strong(),
                );
                ui.label(
                    RichText::new("Enter instructions for how to rewrite the selected text:")
                        .font(FontId::proportional(12.0))
                        .color(theme.text_secondary),
                );
                ui.add_space(4.0);

                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.custom_rewrite_input)
                        .hint_text("e.g. executive summary, academic style, bullet points...")
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut self.focus_rewrite) {
                    edit.request_focus();
                }

                let mut submitted = edit.lost_focus() && ctx.input(|i| i.key_pressed(Key::Enter));

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                    if kbd_button(ui, None, "Rewrite", Some("Enter"), true, theme).clicked() {
                        submitted = true;
                    }
                    if kbd_button(ui, None, "Cancel", Some("Esc"), false, theme).clicked() {
                        self.state = HudState::SelectingAction;
                    }
                });

                if submitted {
                    let input = self.custom_rewrite_input.clone();
                    self.trigger_action(&ctx, action, Some(&input), groq_config, lang);
                }
            }
            HudState::Processing { action_name, started } => {
                let model_short = groq_config
                    .model
                    .split('/')
                    .next_back()
                    .unwrap_or(&groq_config.model)
                    .to_string();
                ui.vertical_centered(|ui| {
                    ui.add_space((ui.available_height() - 102.0).max(0.0) / 2.0);
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("Refining with {model_short}..."))
                            .font(FontId::proportional(14.0))
                            .color(theme.text_primary)
                            .strong(),
                    );
                    ui.label(
                        RichText::new(format!(
                            "Applying action: {action_name} · {:.1} s",
                            started.elapsed().as_secs_f32()
                        ))
                            .font(FontId::proportional(12.0))
                            .color(theme.text_secondary),
                    );
                    // Esc works here but nothing said so; make it discoverable.
                    ui.label(
                        RichText::new("Press Esc to cancel")
                            .font(FontId::proportional(11.0))
                            .color(theme.text_tertiary),
                    );
                    ui.add_space(8.0);
                });
            }
            HudState::DiffView {
                original_text,
                refined_text,
                diff_chunks,
                stats,
                action_name,
                model,
                duration_ms,
                applied,
                copied,
            } => {
                let status = if *applied && self.source == Source::Clipboard {
                    format!("{action_name} pasted")
                } else if *applied || self.demo_sticky {
                    format!("{action_name} applied")
                } else if *copied {
                    format!("{action_name} copied")
                } else if original_text == refined_text {
                    "No changes needed".into()
                } else {
                    "Result ready to copy".into()
                };
                let secs = *duration_ms as f64 / 1000.0;
                let duration_str = if secs >= 1.0 {
                    format!("{secs:.1} s")
                } else {
                    format!("{duration_ms} ms")
                };
                let model_short = model.split('/').next_back().unwrap_or(model);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if *applied || *copied || self.demo_sticky {
                            icons::CHECK_MARK
                        } else {
                            icons::COPY
                        })
                        .font(FontId::proportional(16.0))
                        .color(theme.diff_add_text),
                    );
                    ui.label(
                        RichText::new(status)
                            .font(FontId::proportional(16.0))
                            .color(theme.text_primary)
                            .strong(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} · {}", duration_str, model_short))
                                .font(FontId::proportional(12.0))
                                .color(theme.text_secondary),
                        );
                    });
                });

                let changed = diff_chunks
                    .iter()
                    .filter(|c| !matches!(c.kind, crate::diff::DiffKind::Equal))
                    .count();
                let change_word = if changed == 1 { "change" } else { "changes" };
                let placement = if *applied && self.source == Source::Clipboard {
                    " · pasted at your cursor"
                } else if *applied {
                    " · replaced in your text"
                } else if *copied {
                    " · on your clipboard, paste with Ctrl+V"
                } else if original_text != refined_text {
                    " · not pasted, copy to use it"
                } else {
                    ""
                };
                ui.label(
                    RichText::new(format!(
                        "{changed} {change_word}{placement} — {} → {} words",
                        stats.original_words, stats.refined_words
                    ))
                    .font(FontId::proportional(12.0))
                    .color(theme.text_secondary),
                );

                ui.add_space(10.0);

                let diff_height = (ui.available_height() - 46.0).max(40.0);
                egui::Frame::new()
                    .fill(theme.background)
                    .stroke(Stroke::new(1.0, theme.border))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::same(12))
                    .show(ui, |ui| {
                        let max_height = (diff_height - 26.0).max(14.0);
                        let shown = egui::ScrollArea::vertical()
                            .max_height(max_height)
                            // egui's default keeps the box 64 px tall even
                            // for one line, which the fitted window cannot
                            // account for.
                            .min_scrolled_height(20.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                render_diff_view(ui, diff_chunks, theme);
                            });
                        // Everything but the diff box keeps its size, so the
                        // fitting window is this one minus the box's spare room.
                        let wanted = shown.content_size.y.max(20.0);
                        // Never taller than the palette was.
                        let cap = self.palette_height.unwrap_or(f32::INFINITY);
                        fit = Some((window - max_height + wanted).min(cap));
                    });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    // Every verb carries an icon + label + keycap chip: one
                    // consistent pattern across the app.
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                    let copy = kbd_button(ui, Some(icons::COPY), "Copy", Some("Ctrl+C"), false, theme)
                        .clicked()
                        || ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, Key::C));
                    if copy && crate::clipboard::copy_refinement(refined_text) {
                        copied_now.set(true);
                    }

                    if *applied
                        && (kbd_button(
                            ui,
                            Some(icons::UNDO),
                            "Undo",
                            Some("Ctrl+Z"),
                            false,
                            theme,
                        )
                        .clicked()
                            || ctx.input_mut(|input| {
                                input.consume_key(egui::Modifiers::CTRL, Key::Z)
                            }))
                        && crate::clipboard::undo_in_target(target(self.target_hwnd))
                    {
                        should_close.set(true);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kbd_button(
                            ui,
                            Some(icons::CHECK_MARK),
                            "Done",
                            Some("Esc"),
                            true,
                            theme,
                        )
                        .clicked()
                        {
                            should_close.set(true);
                        }
                    });
                });
            }
        }

        if let Some(fit) = fit {
            if matches!(self.state, HudState::SelectingAction) {
                self.palette_height = Some(fit);
                self.remember_height(settings, fit);
            }
            self.fit_height = Some(fit);
        }
        if copied_now.get() {
            // The user wants the result on the clipboard.
            self.snapshot = None;
        }
        if should_close.get() {
            self.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_picked_during_the_check_waits_and_uses_a_late_selection() {
        let ctx = egui::Context::default();
        let actions = crate::actions::default_actions();
        let config = GroqConfig::default();
        let mut hud = Hud::new();
        hud.open("copied".into(), Source::Clipboard, true, 0, 0, 0, None);

        hud.activate(&ctx, &actions, 0, &config, "auto");
        assert!(matches!(hud.state, HudState::Processing { .. }));
        assert!(hud.queued_run.is_some() && hud.worker_rx.is_none());

        hud.resolve_selection(&ctx, Some("selected".into()));
        assert_eq!((hud.source, hud.original_text.as_str()), (Source::Selection, "selected"));
        assert!(hud.queued_run.is_none() && hud.worker_rx.is_some());

        // A result for an older palette session changes nothing.
        hud.resolve_selection(&ctx, Some("late".into()));
        assert_eq!(hud.original_text, "selected");
    }

    #[test]
    fn without_a_late_selection_the_copied_text_stays() {
        let ctx = egui::Context::default();
        let mut hud = Hud::new();
        hud.open("copied".into(), Source::Clipboard, true, 0, 0, 0, None);
        hud.resolve_selection(&ctx, None);
        assert_eq!((hud.source, hud.original_text.as_str()), (Source::Clipboard, "copied"));
    }
}
