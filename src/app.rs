//! Refined application root: manages HUD viewport, Studio window, tray icon, and hotkey triggers.

use crate::hud::{Hud, HotkeyEvent};
use crate::store::{HotkeyConfig, Store, ThemeMode};
use crate::studio::Studio;
#[cfg(feature = "demo")]
use crate::studio::StudioTab;
use crate::theme::{self, SpectrumTheme};
use crate::tray::{self, Tray};
use eframe::egui::{self, Ui, ViewportCommand, ViewportId};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
#[cfg(windows)]
use windows::core::{w, PCWSTR};
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
#[cfg(windows)]
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    OpenEventW, SetEvent, WaitForSingleObject, INFINITE, SYNCHRONIZATION_SYNCHRONIZE,
};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsWindowVisible};

/// Wakes the running app when a second launch asks for Studio.
#[cfg(windows)]
pub type RestoreSignal = HANDLE;
/// Receives "show" and "trigger" from later launches.
#[cfg(target_os = "linux")]
pub type RestoreSignal = std::os::unix::net::UnixListener;

/// Demo / capture options. Compiled out of shipped binaries - the fields
/// and the argument parser only exist in `--features demo` builds.
#[derive(Default)]
#[cfg_attr(not(feature = "demo"), allow(dead_code))]
pub struct DemoOptions {
    pub active: bool,
    pub size: Option<[f32; 2]>,
    pub tab: Option<String>,
    pub run: Option<String>,
}

impl DemoOptions {
    #[cfg(feature = "demo")]
    pub fn parse() -> Self {
        Self {
            active: std::env::args().any(|a| a == "--demo"),
            size: std::env::args().find_map(|a| {
                let s = a.strip_prefix("--demo-size=")?;
                let (w, h) = s.split_once('x')?;
                Some([w.parse::<f32>().ok()?, h.parse::<f32>().ok()?])
            }),
            tab: std::env::args().find_map(|a| a.strip_prefix("--demo-tab=").map(str::to_string)),
            run: std::env::args().find_map(|a| a.strip_prefix("--demo-run=").map(str::to_string)),
        }
    }

    #[cfg(not(feature = "demo"))]
    pub fn none() -> Self {
        Self::default()
    }
}

pub struct RefinedApp {
    pub store: Arc<Mutex<Store>>,
    pub hud: Arc<Mutex<Hud>>,
    pub studio: Studio,
    pub studio_open: Arc<AtomicBool>,
    pub _tray: Tray,
    pub hotkey_rx: Arc<Mutex<Receiver<HotkeyEvent>>>,
    pub hotkey_failed: Arc<AtomicBool>,
    pub quitting: Arc<AtomicBool>,
    #[cfg(windows)]
    pub restore_event: HANDLE,
    hotkey_listener: Option<std::thread::JoinHandle<()>>,
    restore_listener: Option<std::thread::JoinHandle<()>>,
    root_window_hidden: bool,
    #[cfg(windows)]
    root_hwnd: HWND,
    /// eframe shows the root window after its first painted frame, even
    /// when it starts hidden. Linux hides it again after that frame.
    #[cfg(not(windows))]
    root_painted: bool,
    #[cfg(not(windows))]
    hide_after_first_paint: bool,
    fonts_loaded: bool,
    /// Where the palette was last shown, kept while it is hidden.
    hud_geometry: (egui::Pos2, f32),
    /// Live keybind shared with the hotkey thread; bumped via
    /// `hotkey_version` after a Settings change to trigger re-registration.
    pub hotkey: Arc<Mutex<HotkeyConfig>>,
    pub hotkey_version: Arc<AtomicU64>,
    pub hotkey_applied: HotkeyConfig,
    #[cfg(feature = "demo")]
    demo_hud_pending: bool,
    #[cfg(feature = "demo")]
    demo_run_action: Option<String>,
}

impl RefinedApp {
    pub fn new(
        cc: &eframe::CreationContext,
        store: Arc<Mutex<Store>>,
        hotkey_failed: Arc<AtomicBool>,
        restore_event: RestoreSignal,
        quitting: Arc<AtomicBool>,
        initially_visible: bool,
        #[cfg_attr(not(feature = "demo"), allow(unused_variables))] demo_opts: DemoOptions,
    ) -> Self {
        // Hotkey listener: started here, not in main, because it needs the
        // egui context to wake the UI for immediate HUD opens. The combo is
        // user-configurable; the listener re-registers when the version is
        // bumped from `logic` after a Settings change.
        let hotkey_cfg = { store.lock().unwrap().settings.hotkey.clone() };
        let hotkey = Arc::new(Mutex::new(hotkey_cfg.clone()));
        let hotkey_version = Arc::new(AtomicU64::new(1));
        let (hotkey_tx, hotkey_rx) = std::sync::mpsc::channel();
        #[cfg(target_os = "linux")]
        let trigger_tx = hotkey_tx.clone();
        let hotkey_listener = crate::hotkey::start_hotkey_listener(
            cc.egui_ctx.clone(),
            hotkey_tx,
            hotkey.clone(),
            hotkey_version.clone(),
            quitting.clone(),
            hotkey_failed.clone(),
        );

        let studio_open = Arc::new(AtomicBool::new(initially_visible));
        let tray = Tray::new(
            cc.egui_ctx.clone(),
            quitting.clone(),
            studio_open.clone(),
            format!(
                "Refined - {}+{} Text Refiner",
                hotkey_cfg.modifier, hotkey_cfg.key
            ),
        );

        // Persist settings once at startup so the on-disk file always
        // reflects the current schema after an app update.
        {
            let store = store.lock().unwrap();
            store.save_settings();
        }

        let restore_ctx = cc.egui_ctx.clone();
        #[cfg(windows)]
        let restore_quitting = quitting.clone();
        let restore_studio_open = studio_open.clone();
        #[cfg(target_os = "linux")]
        let restore_listener = std::thread::spawn(move || {
            crate::instance_linux::listen(restore_event, |message| {
                if message == crate::instance_linux::TRIGGER {
                    crate::hotkey::trigger(&restore_ctx, &trigger_tx);
                } else if message == crate::instance_linux::SHOW {
                    restore_studio_open.store(true, Ordering::Relaxed);
                    restore_ctx.request_repaint_of(ViewportId::ROOT);
                }
            });
        });
        #[cfg(windows)]
        let restore_listener = std::thread::spawn(move || {
            let Ok(event) =
                (unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, crate::RESTORE_EVENT) })
            else {
                return;
            };
            loop {
                if unsafe { WaitForSingleObject(event, INFINITE) } != WAIT_OBJECT_0 {
                    break;
                }
                if restore_quitting.load(Ordering::Relaxed) {
                    break;
                }
                restore_studio_open.store(true, Ordering::Relaxed);
                restore_ctx.request_repaint_of(ViewportId::ROOT);
            }
            unsafe {
                let _ = CloseHandle(event);
            }
        });

        #[cfg(feature = "demo")]
        let demo_hud_pending =
            demo_opts.active && (demo_opts.tab.is_none() || demo_opts.run.is_some());
        #[cfg(feature = "demo")]
        let demo_run_action = demo_opts.run.clone();

        #[cfg(windows)]
        let root_hwnd =
            unsafe { FindWindowW(PCWSTR::null(), w!("Refined Studio")) }.unwrap_or_default();
        #[cfg(windows)]
        if !initially_visible {
            set_studio_cloaked(root_hwnd, true);
        }
        // Get the first paint, and the window it maps, over with at startup.
        #[cfg(not(windows))]
        if !initially_visible {
            cc.egui_ctx
                .send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
        }

        Self {
            store,
            hud: Arc::new(Mutex::new(Hud::new())),
            studio: {
                #[cfg_attr(not(feature = "demo"), allow(unused_mut))]
                let mut s = Studio::new();
                #[cfg(feature = "demo")]
                if let Some(tab) = demo_opts.tab.as_deref() {
                    s.current_tab = match tab {
                        "statistics" => StudioTab::Statistics,
                        "actions" => StudioTab::Actions,
                        "settings" => StudioTab::Settings,
                        _ => StudioTab::History,
                    };
                }
                s
            },
            studio_open,
            _tray: tray,
            hotkey_rx: Arc::new(Mutex::new(hotkey_rx)),
            hotkey_failed,
            quitting,
            #[cfg(windows)]
            restore_event,
            hotkey_listener: Some(hotkey_listener),
            restore_listener: Some(restore_listener),
            root_window_hidden: !initially_visible,
            #[cfg(windows)]
            root_hwnd,
            #[cfg(not(windows))]
            root_painted: false,
            #[cfg(not(windows))]
            hide_after_first_paint: !initially_visible,
            fonts_loaded: false,
            hud_geometry: (egui::Pos2::new(200.0, 200.0), 300.0),
            hotkey,
            hotkey_version,
            hotkey_applied: hotkey_cfg,
            #[cfg(feature = "demo")]
            demo_hud_pending,
            #[cfg(feature = "demo")]
            demo_run_action,
        }
    }
}

/// Opens the palette for shortcut presses and applies late selection
/// checks. Returns whether the palette opened.
///
/// The palette's own frame calls this first: eframe delays repaints of a
/// hidden window by up to 100 ms when another thread asks for them, and on
/// Windows the palette's window stays visible to eframe, only cloaked.
fn handle_hotkey_events(
    events: &Mutex<Receiver<HotkeyEvent>>,
    hud: &Mutex<Hud>,
    store: &Mutex<Store>,
    ctx: &egui::Context,
) -> bool {
    let Ok(events) = events.try_lock() else { return false };
    let mut opened = false;
    for event in events.try_iter() {
        let payload = match event {
            HotkeyEvent::Open(payload) => payload,
            HotkeyEvent::SelectionFound(text) => {
                hud.lock().unwrap().resolve_selection(ctx, Some(text));
                continue;
            }
            HotkeyEvent::SelectionChecked => {
                hud.lock().unwrap().resolve_selection(ctx, None);
                continue;
            }
        };
        if payload.source != crate::hud::Source::Nothing {
            crate::groq::warm_up();
        }
        let paste_copied = store.lock().unwrap().settings.paste_copied_text;
        let mut hud = hud.lock().unwrap();
        hud.paste_copied = paste_copied;
        hud.open(
            payload.selected_text,
            payload.source,
            payload.detecting,
            payload.cursor_x,
            payload.cursor_y,
            payload.target_hwnd,
            payload.snapshot,
        );
        // The builder only moves the window when the position changes,
        // and the palette may have been dragged elsewhere since. A parked
        // window moves when it is presented, after drawing off screen.
        if !hud.parked() {
            ctx.send_viewport_cmd_to(
                crate::hud::viewport_id(),
                ViewportCommand::OuterPosition(hud.position),
            );
        }
        ctx.request_repaint_of(crate::hud::viewport_id());
        opened = true;
    }
    opened
}

#[cfg(windows)]
fn set_studio_cloaked(hwnd: HWND, hidden: bool) {
    let cloak = i32::from(hidden);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            std::ptr::from_ref(&cloak).cast(),
            std::mem::size_of_val(&cloak) as u32,
        );
    }
}

impl eframe::App for RefinedApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.quitting.store(true, Ordering::Relaxed);
        // Quitting can also strand a debounced settings save.
        if self.studio.take_pending_save() {
            if let Ok(s) = self.store.lock() {
                s.save_settings();
            }
        }
        #[cfg(windows)]
        unsafe {
            let _ = SetEvent(self.restore_event);
        }
        #[cfg(target_os = "linux")]
        crate::instance_linux::release();
        if let Some(listener) = self.restore_listener.take() {
            let _ = listener.join();
        }
        if let Some(listener) = self.hotkey_listener.take() {
            let _ = listener.join();
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting.load(Ordering::Relaxed) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.studio_open.store(false, Ordering::Relaxed);
            if self.studio.take_pending_save() {
                self.store.lock().unwrap().save_settings();
            }
        }

        let studio_hidden = !self.studio_open.load(Ordering::Relaxed);
        if studio_hidden {
            #[cfg(windows)]
            let still_shown = unsafe { IsWindowVisible(self.root_hwnd).as_bool() };
            #[cfg(not(windows))]
            let still_shown =
                self.root_painted && std::mem::take(&mut self.hide_after_first_paint);
            if !self.root_window_hidden || still_shown {
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                // eframe can show the root after the first painted frame.
                ctx.request_repaint();
            }
        } else if self.root_window_hidden {
            #[cfg(windows)]
            set_studio_cloaked(self.root_hwnd, false);
            tray::show_studio_window(ctx);
        }
        self.root_window_hidden = studio_hidden;

        if handle_hotkey_events(&self.hotkey_rx, &self.hud, &self.store, ctx) && studio_hidden {
            // The root draws the palette's window; it is hidden itself.
            ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
            ctx.request_repaint();
        }

        let hud_id = crate::hud::viewport_id();
        if ctx.input(|i| i.raw.viewports.contains_key(&hud_id)) {
            let hud = self.hud.lock().unwrap();
            if hud.is_visible && !hud.presented {
                ctx.send_viewport_cmd_to(hud_id, ViewportCommand::RequestPaintWhileHidden);
                ctx.request_repaint_of(hud_id);
            }
        }

        // Push keybind changes from Settings to the hotkey listener.
        let hud_open = self.hud.lock().unwrap().is_visible;
        {
            let mut store = self.store.lock().unwrap();
            self.studio.sync_models(ctx, &mut store.settings.groq);
            self.studio.sync_updates(ctx);
            if self.studio.restart_for_update(&mut store, hud_open) {
                self.quitting.store(true, Ordering::Relaxed);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }
            let cfg = &store.settings.hotkey;
            if cfg != &self.hotkey_applied {
                *self.hotkey.lock().unwrap() = cfg.clone();
                self.hotkey_version.fetch_add(1, Ordering::Relaxed);
                self.hotkey_applied = cfg.clone();
            }
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        #[cfg(not(windows))]
        if !std::mem::replace(&mut self.root_painted, true) && self.hide_after_first_paint {
            ctx.request_repaint();
        }

        // Demo mode (`refined --demo`): open the HUD once with sample text so
        // the UI can be inspected without a text selection in another app.
        // `--demo-tab=<name>` opens the Studio directly on a given tab (no HUD,
        // so the dashboard is fully visible for captures).
        // `--demo-run=<action_id>` triggers that action right away (with a real
        // API key in settings this produces a genuine Processing -> Diff flow).
        #[cfg(feature = "demo")]
        {
            if self.demo_hud_pending {
                self.demo_hud_pending = false;
                let sample = "The replacment of human editors with AI is unlikely to happen soon, \
because AI models are unable to distinguishes between facts and convincing-sounding \
nonsense, which is a very serious problem for publishing.\n";
                let mut hud = self.hud.lock().unwrap();
                hud.open(sample.to_string(), crate::hud::Source::Selection, false, 260, 180, 0, None);
                hud.demo_sticky = true;
                self.studio_open.store(true, Ordering::Relaxed);
                ctx.request_repaint();
            }
            if let Some(action) = self.demo_run_action.take() {
                // Demo-only: allow the API key to be supplied via the environment
                // (REFINED_DEMO_KEY) so a live run can be driven without ever
                // persisting a key to disk.
                let (found, mut config) = {
                    let store_guard = self.store.lock().unwrap();
                    let action = store_guard
                        .settings
                        .actions
                        .iter()
                        .find(|a| a.id == action)
                        .cloned();
                    let config = store_guard.settings.groq.clone();
                    (action, config)
                };
                if let Ok(k) = std::env::var("REFINED_DEMO_KEY") {
                    k.clone_into(&mut config.api_key);
                }
                if let Some(action) = found {
                    let auto = "auto".to_string();
                    self.hud
                        .lock()
                        .unwrap()
                        .trigger_action(&ctx, &action, None, &config, &auto);
                }
            }
        }

        // Determine active theme
        let theme_mode = {
            let s = self.store.lock().unwrap();
            s.settings.theme_mode
        };
        let is_dark = match theme_mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => ctx.system_theme() != Some(egui::Theme::Light),
        };
        let spectrum_theme = SpectrumTheme::for_mode(is_dark);
        theme::configure_egui_theme(&ctx, &spectrum_theme);

        let (hud_open, position, height) = {
            let hud = self.hud.lock().unwrap();
            let store = self.store.lock().unwrap();
            (hud.is_visible, hud.position, hud.desired_height(&store.settings))
        };
        if !self.fonts_loaded && (hud_open || self.studio_open.load(Ordering::Relaxed)) {
            theme::setup_custom_fonts(&ctx);
            self.fonts_loaded = true;
        }
        // The palette window lives as long as the app and is only hidden
        // between uses: creating a window and its GL surface on every
        // shortcut press delayed the palette noticeably.
        if hud_open {
            self.hud_geometry = (position, height);
        }
        let (position, height) = self.hud_geometry;
        {
            let hud = self.hud.clone();
            let store = self.store.clone();
            let studio_open = self.studio_open.clone();
            let hotkey_rx = self.hotkey_rx.clone();
            ctx.show_viewport_deferred(
                crate::hud::viewport_id(),
                egui::ViewportBuilder::default()
                    .with_title("Refined HUD")
                    .with_decorations(false)
                    .with_always_on_top()
                    .with_taskbar(false)
                    .with_resizable(false)
                    .with_inner_size([crate::hud::WIDTH, height])
                    .with_position(position)
                    .with_active(false)
                    .with_visible(false),
                move |ui, _| {
                    let ctx = ui.ctx().clone();
                    handle_hotkey_events(&hotkey_rx, &hud, &store, &ctx);
                    let mut hud = hud.lock().unwrap();
                    hud.park(&ctx);
                    if !hud.is_visible || (hud.presented && hud.dismiss_requested(ui)) {
                        hud.close_window(&ctx);
                        return;
                    }

                    let mut store = store.lock().unwrap();
                    hud.poll_worker(&ctx, &mut |entry| store.add_history(entry));
                    let settings = &mut store.settings;
                    let previous_language = (
                        settings.selected_language.clone(),
                        settings.custom_language.clone(),
                    );
                    let mut open_studio = false;
                    theme::configure_egui_theme(&ctx, &spectrum_theme);
                    ui.painter()
                        .rect_filled(ui.max_rect(), 0, spectrum_theme.surface);
                    egui::Frame::new()
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            hud.render_ui(ui, settings, &spectrum_theme, &mut || {
                                open_studio = true
                            });
                        });

                    if previous_language.0 != settings.selected_language
                        || previous_language.1 != settings.custom_language
                    {
                        store.save_settings();
                    }
                    if !hud.is_visible {
                        hud.close_window(&ctx);
                    } else {
                        let next_height = hud.desired_height(&store.settings);
                        let window_height = ctx.content_rect().height();
                        if (next_height - window_height).abs() > 0.5 {
                            ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(
                                crate::hud::WIDTH,
                                next_height,
                            )));
                        }
                        if !hud.presented {
                            if hud.ready_to_present(window_height, next_height) {
                                hud.present(&ctx);
                            } else {
                                ctx.request_repaint();
                            }
                        }
                        if (next_height - height).abs() > 0.5 {
                            // Keeps the root's window builder in step.
                            ctx.request_repaint_of(ViewportId::ROOT);
                        }
                    }
                    if open_studio {
                        studio_open.store(true, Ordering::Relaxed);
                        ctx.request_repaint_of(ViewportId::ROOT);
                    }
                },
            );
            if hud_open && !self.hud.lock().unwrap().presented {
                ctx.request_repaint();
            }
        }

        let is_studio_open = self.studio_open.load(Ordering::Relaxed);
        if is_studio_open {
            egui::Frame::new()
                .fill(spectrum_theme.background)
                .inner_margin(egui::Margin::symmetric(16, 12))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    let mut store_guard = self.store.lock().unwrap();
                    self.studio.hotkey_failed = self
                        .hotkey_failed
                        .load(std::sync::atomic::Ordering::Relaxed);
                    self.studio
                        .update(ui, &mut store_guard, &spectrum_theme, hud_open);
                });
        } else {
            // Hiding the Studio can strand a debounced settings save that
            // only Studio::update would have flushed.
            if self.studio.take_pending_save() {
                if let Ok(s) = self.store.lock() {
                    s.save_settings();
                }
            }
        }
    }
}
