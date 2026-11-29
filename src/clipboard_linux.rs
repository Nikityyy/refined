//! Linux selection capture and replacement on X11.
//!
//! This mirrors the Windows module. Ctrl+C copies the selection, after the
//! clipboard was saved ([`ClipboardSnapshot`]); the result is pasted with
//! Ctrl+V; and the saved clipboard comes back once the editor has read the
//! result. Refined owns the clipboard itself, so it learns which process
//! read the result (through the X-Resource extension) and when.
//!
//! Terminals use Ctrl+C to interrupt programs, so there the highlighted
//! text is read from the primary selection, and results are only copied.

use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, Property,
    SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::NONE;

#[derive(Debug, Clone)]
pub struct CapturedSelection {
    pub text: String,
    pub target_window: isize,
    pub source: crate::hud::Source,
    pub snapshot: Option<ClipboardSnapshot>,
}

/// Clipboard formats worth keeping: text, rich text, images, and files.
/// Others repeat these in another form or belong to the app that copied.
const SAVED_TARGETS: [&str; 11] = [
    "UTF8_STRING",
    "text/plain;charset=utf-8",
    "STRING",
    "TEXT",
    "text/plain",
    "text/html",
    "text/rtf",
    "application/rtf",
    "image/png",
    "text/uri-list",
    "x-special/gnome-copied-files",
];
/// The whole snapshot is skipped above this size, such as a huge image.
const SNAPSHOT_LIMIT: usize = 64 << 20;

struct Atoms {
    clipboard: Atom,
    primary: Atom,
    targets: Atom,
    incr: Atom,
    utf8: Atom,
    html: Atom,
    property: Atom,
    wm_class: Atom,
    saved: Vec<Atom>,
}

impl Atoms {
    fn new(conn: &RustConnection) -> Option<Self> {
        let intern = |name: &str| -> Option<Atom> {
            Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom)
        };
        Some(Self {
            clipboard: intern("CLIPBOARD")?,
            primary: AtomEnum::PRIMARY.into(),
            targets: intern("TARGETS")?,
            incr: intern("INCR")?,
            utf8: intern("UTF8_STRING")?,
            html: intern("text/html")?,
            property: intern("REFINED_SELECTION")?,
            wm_class: AtomEnum::WM_CLASS.into(),
            saved: SAVED_TARGETS.iter().map(|name| intern(name)).collect::<Option<_>>()?,
        })
    }
}

fn connect(event_mask: EventMask) -> Option<(RustConnection, Window, Atoms)> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let window = conn.generate_id().ok()?;
    conn.create_window(
        0,
        window,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        0,
        &CreateWindowAux::new().event_mask(event_mask),
    )
    .ok()?;
    let atoms = Atoms::new(&conn)?;
    Some((conn, window, atoms))
}

/// Reads selections on its own connection, so the replies cannot mix with
/// the events the owner thread handles.
struct Reader {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
}

fn reader() -> Option<MutexGuard<'static, Reader>> {
    static READER: OnceLock<Option<Mutex<Reader>>> = OnceLock::new();
    READER
        .get_or_init(|| {
            let (conn, window, atoms) = connect(EventMask::PROPERTY_CHANGE)?;
            Some(Mutex::new(Reader { conn, window, atoms }))
        })
        .as_ref()?
        .lock()
        .ok()
}

impl Reader {
    /// The selection's data in the format `target`, or None if its owner
    /// does not offer it.
    fn read(&self, selection: Atom, target: Atom) -> Option<Vec<u8>> {
        while let Ok(Some(_)) = self.conn.poll_for_event() {}
        self.conn
            .convert_selection(self.window, selection, target, self.atoms.property, x11rb::CURRENT_TIME)
            .ok()?;
        self.conn.flush().ok()?;
        let deadline = Instant::now() + Duration::from_millis(500);
        let notify = loop {
            match self.conn.poll_for_event().ok()? {
                Some(Event::SelectionNotify(notify)) if notify.requestor == self.window => break notify,
                Some(_) => {}
                None if Instant::now() >= deadline => return None,
                None => sleep(Duration::from_millis(1)),
            }
        };
        if notify.property == NONE {
            return None;
        }
        let reply = self.property()?;
        if reply.type_ == self.atoms.incr {
            return self.read_increments();
        }
        Some(reply.value)
    }

    /// Reads and deletes the property, which tells an owner sending in
    /// increments to send the next one.
    fn property(&self) -> Option<x11rb::protocol::xproto::GetPropertyReply> {
        self.conn
            .get_property(true, self.window, self.atoms.property, AtomEnum::ANY, 0, u32::MAX / 4)
            .ok()?
            .reply()
            .ok()
    }

    fn read_increments(&self) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.conn.poll_for_event().ok()? {
                Some(Event::PropertyNotify(event))
                    if event.window == self.window
                        && event.atom == self.atoms.property
                        && event.state == Property::NEW_VALUE =>
                {
                    let chunk = self.property()?.value;
                    if chunk.is_empty() {
                        return Some(data);
                    }
                    data.extend_from_slice(&chunk);
                    if data.len() > SNAPSHOT_LIMIT {
                        return None;
                    }
                }
                Some(_) => {}
                None if Instant::now() >= deadline => return None,
                None => sleep(Duration::from_millis(1)),
            }
        }
    }

    /// The text of a selection, with `<sub>` and `<sup>` tags restored from
    /// its HTML version when the source app offers one.
    fn text(&self, selection: Atom) -> Option<String> {
        let text = self
            .read(selection, self.atoms.utf8)
            .or_else(|| self.read(selection, self.atoms.saved[1]))
            .or_else(|| self.read(selection, self.atoms.saved[2]))?;
        let text = String::from_utf8_lossy(&text).into_owned();
        if text.trim().is_empty() {
            return None;
        }
        let html = self
            .read(selection, self.atoms.html)
            .map(|html| String::from_utf8_lossy(&html).into_owned());
        Some(crate::rich_text::mark_scripts(&text, html.as_deref(), None).unwrap_or(text))
    }
}

/// What Refined offers on the clipboard: a result, or a restored snapshot.
struct Offer {
    data: Vec<(Atom, Vec<u8>)>,
    /// The process whose reads count as the paste; 0 counts every reader.
    target_process: u32,
    reads: u32,
    last_read: Option<Instant>,
}

struct Shared {
    /// Counts clipboard owner changes, like Windows' clipboard sequence.
    sequence: u64,
    owner: Window,
    /// None once another app took the clipboard.
    offer: Option<Offer>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { sequence: 0, owner: NONE, offer: None });
static CHANGED: Condvar = Condvar::new();

/// Owns the clipboard for Refined and follows its changes, on a thread
/// that waits for X events.
struct Owner {
    conn: RustConnection,
    window: Window,
    atoms: Atoms,
}

fn owner() -> Option<&'static Owner> {
    static OWNER: OnceLock<Option<Owner>> = OnceLock::new();
    let owner = OWNER
        .get_or_init(|| {
            let (conn, window, atoms) = connect(EventMask::NO_EVENT)?;
            conn.xfixes_query_version(5, 0).ok()?.reply().ok()?;
            conn.xfixes_select_selection_input(
                window,
                atoms.clipboard,
                SelectionEventMask::SET_SELECTION_OWNER
                    | SelectionEventMask::SELECTION_WINDOW_DESTROY
                    | SelectionEventMask::SELECTION_CLIENT_CLOSE,
            )
            .ok()?;
            // Optional: without it, every reader counts as the editor.
            let _ = conn.res_query_version(1, 2).map(|cookie| cookie.reply());
            conn.flush().ok()?;
            Some(Owner { conn, window, atoms })
        })
        .as_ref()?;
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(move || {
            while let Ok(event) = owner.conn.wait_for_event() {
                owner.handle(event);
            }
        });
    });
    Some(owner)
}

impl Owner {
    fn handle(&self, event: Event) {
        match event {
            Event::XfixesSelectionNotify(event) if event.selection == self.atoms.clipboard => {
                let mut shared = SHARED.lock().unwrap();
                shared.sequence += 1;
                shared.owner = event.owner;
                CHANGED.notify_all();
            }
            Event::SelectionClear(event) if event.selection == self.atoms.clipboard => {
                SHARED.lock().unwrap().offer = None;
                CHANGED.notify_all();
            }
            Event::SelectionRequest(request) => self.serve(&request),
            _ => {}
        }
    }

    fn serve(&self, request: &SelectionRequestEvent) {
        // Clients older than ICCCM 2 leave the property empty.
        let property = if request.property == NONE { request.target } else { request.property };
        let mut served = false;
        if request.selection == self.atoms.clipboard {
            let mut shared = SHARED.lock().unwrap();
            if let Some(offer) = shared.offer.as_mut() {
                if request.target == self.atoms.targets {
                    let mut targets = vec![self.atoms.targets];
                    targets.extend(offer.data.iter().map(|(target, _)| *target));
                    served = self
                        .conn
                        .change_property32(PropMode::REPLACE, request.requestor, property, AtomEnum::ATOM, &targets)
                        .is_ok();
                } else if let Some((_, bytes)) = offer.data.iter().find(|(t, _)| *t == request.target) {
                    served = bytes.len() + 64 < self.conn.maximum_request_bytes()
                        && self
                            .conn
                            .change_property8(PropMode::REPLACE, request.requestor, property, request.target, bytes)
                            .is_ok();
                    // A clipboard manager reading along is not the paste.
                    let reader = self.process(request.requestor);
                    if served
                        && (offer.target_process == 0 || reader == 0 || reader == offer.target_process)
                    {
                        offer.reads += 1;
                        offer.last_read = Some(Instant::now());
                        CHANGED.notify_all();
                    }
                }
            }
        }
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if served { property } else { NONE },
        };
        let _ = self.conn.send_event(false, request.requestor, EventMask::NO_EVENT, notify);
        let _ = self.conn.flush();
    }

    /// The process that created a window, or 0 if the server cannot say.
    fn process(&self, window: Window) -> u32 {
        let spec = ClientIdSpec { client: window, mask: ClientIdMask::LOCAL_CLIENT_PID };
        self.conn
            .res_query_client_ids(&[spec])
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.ids.first().and_then(|id| id.value.first().copied()))
            .unwrap_or(0)
    }

    /// Takes the clipboard with `data`; empty data leaves it empty.
    fn offer(&self, data: Vec<(Atom, Vec<u8>)>, target_process: u32) -> bool {
        let owner = if data.is_empty() { NONE } else { self.window };
        SHARED.lock().unwrap().offer =
            (!data.is_empty()).then_some(Offer { data, target_process, reads: 0, last_read: None });
        self.conn
            .set_selection_owner(owner, self.atoms.clipboard, x11rb::CURRENT_TIME)
            .is_ok()
            && self.conn.flush().is_ok()
            && self
                .conn
                .get_selection_owner(self.atoms.clipboard)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.owner == owner)
    }
}

fn sequence() -> u64 {
    SHARED.lock().unwrap().sequence
}

/// Waits until the clipboard changes from `old`, at most until `budget`
/// has passed since `since`.
fn clipboard_changed(old: u64, budget: Duration, since: Instant) -> bool {
    let mut shared = SHARED.lock().unwrap();
    while shared.sequence == old {
        let Some(left) = budget.checked_sub(since.elapsed()) else { return false };
        shared = CHANGED.wait_timeout(shared, left).unwrap().0;
    }
    true
}

/// The clipboard as it was before the shortcut's copy.
#[derive(Debug, Clone)]
pub struct ClipboardSnapshot {
    sequence: u64,
    /// Empty when the clipboard was empty.
    data: Vec<(Atom, Vec<u8>)>,
}

impl ClipboardSnapshot {
    /// None when the clipboard holds nothing that can be put back.
    fn take() -> Option<Self> {
        let owner = owner()?;
        let sequence = sequence();
        let empty = owner
            .conn
            .get_selection_owner(owner.atoms.clipboard)
            .ok()?
            .reply()
            .ok()?
            .owner
            == NONE;
        if empty {
            return Some(Self { sequence, data: Vec::new() });
        }
        let reader = reader()?;
        let offered: Vec<Atom> = reader
            .read(reader.atoms.clipboard, reader.atoms.targets)?
            .chunks_exact(4)
            .map(|atom| u32::from_ne_bytes([atom[0], atom[1], atom[2], atom[3]]))
            .collect();
        let mut size = 0;
        let mut data = Vec::new();
        for target in reader.atoms.saved.iter().filter(|target| offered.contains(target)) {
            if let Some(bytes) = reader.read(reader.atoms.clipboard, *target) {
                size += bytes.len();
                data.push((*target, bytes));
            }
        }
        (size <= SNAPSHOT_LIMIT && !data.is_empty()).then_some(Self { sequence, data })
    }

    fn restore(&self) -> bool {
        owner().is_some_and(|owner| owner.offer(self.data.clone(), 0))
    }

    /// Puts the clipboard back after the palette closed without pasting,
    /// if the shortcut's copy changed it. A later copy in another app is
    /// left alone.
    pub fn restore_if_copied_by(self, target_window: isize) -> bool {
        let Some(owner) = owner() else { return false };
        let (sequence, current) = {
            let shared = SHARED.lock().unwrap();
            (shared.sequence, shared.owner)
        };
        if sequence == self.sequence || current == owner.window {
            return false;
        }
        let copier = owner.process(current);
        if copier != 0 && copier != owner.process(target_window as Window) {
            return false;
        }
        self.restore()
    }
}

/// Terminals interrupt the running program on Ctrl+C.
fn is_terminal(window: Window) -> bool {
    let Some(reader) = reader() else { return false };
    let class = reader
        .conn
        .get_property(false, window, reader.atoms.wm_class, AtomEnum::STRING, 0, 256)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| String::from_utf8_lossy(&reply.value).to_lowercase())
        .unwrap_or_default();
    [
        "term", "konsole", "alacritty", "kitty", "tilix", "terminator", "guake", "yakuake",
        "rxvt", "wezterm", "foot", "ghostty", "st-256color", "terminology", "cool-retro",
    ]
    .iter()
    .any(|name| class.contains(name))
}

/// Most apps answer Ctrl+C within this time. Without an answer by then,
/// the palette opens with the clipboard text while [`PendingSelection`]
/// keeps watching for a slow app's copy.
const QUICK_COPY: Duration = Duration::from_millis(60);
/// Heavy documents can take longer; the first copy gets this long in total.
const FIRST_COPY: Duration = Duration::from_millis(120);
/// A second Ctrl+C for apps that dropped the first, with its own budget.
const SECOND_COPY: Duration = Duration::from_millis(300);

/// Reads the highlighted text, or the clipboard text when nothing is
/// highlighted. Images and files carry no text. Returns None only when
/// focus moved away during the capture.
pub fn capture_selection_with_window() -> Option<(CapturedSelection, Option<PendingSelection>)> {
    use crate::hud::Source;
    let target = crate::x11::active_window().unwrap_or(NONE);
    let source_of = |text: &Option<String>, selected: bool| match (text, selected) {
        (None, _) => Source::Nothing,
        (Some(_), true) => Source::Selection,
        (Some(_), false) => Source::Clipboard,
    };
    if target == NONE || is_terminal(target) {
        let reader = reader()?;
        let primary = reader.text(reader.atoms.primary);
        let selected = primary.is_some();
        let text = primary.or_else(|| reader.text(reader.atoms.clipboard));
        let source = source_of(&text, selected);
        let capture = CapturedSelection {
            text: text.unwrap_or_default(),
            target_window: target as isize,
            source,
            snapshot: None,
        };
        return Some((capture, None));
    }
    owner()?;
    let snapshot = ClipboardSnapshot::take();
    let old = snapshot.as_ref().map_or_else(sequence, |snapshot| snapshot.sequence);
    crate::x11::send_ctrl(u32::from(b'c'));
    let started = Instant::now();
    let changed = clipboard_changed(old, QUICK_COPY, started);
    if crate::x11::active_window() != Some(target) {
        if let Some(snapshot) = snapshot {
            snapshot.restore_if_copied_by(target as isize);
        }
        return None;
    }
    let text = {
        let reader = reader()?;
        reader.text(reader.atoms.clipboard)
    };
    let capture = CapturedSelection {
        source: source_of(&text, changed),
        text: text.unwrap_or_default(),
        target_window: target as isize,
        snapshot,
    };
    let pending = (!changed).then_some(PendingSelection { target, old, started });
    Some((capture, pending))
}

/// The rest of the selection check after the palette has opened.
pub struct PendingSelection {
    target: Window,
    old: u64,
    started: Instant,
}

impl PendingSelection {
    /// Waits out the copy budgets. Returns the selected text if a slow app
    /// answered after all, or None when nothing was selected.
    pub fn finish(self) -> Option<String> {
        let mut changed = clipboard_changed(self.old, FIRST_COPY, self.started);
        if !changed {
            if crate::x11::active_window() == Some(self.target) {
                crate::x11::send_ctrl(u32::from(b'c'));
                changed = clipboard_changed(self.old, SECOND_COPY, Instant::now());
            } else {
                changed = clipboard_changed(self.old, FIRST_COPY + SECOND_COPY, self.started);
            }
        }
        changed.then(|| reader().and_then(|reader| reader.text(reader.atoms.clipboard)))?
    }
}

/// The clipboard formats of a result: HTML when it has formatting, and
/// always plain text.
fn refinement_data(text: &str) -> Vec<(Atom, Vec<u8>)> {
    let Some(owner) = owner() else { return Vec::new() };
    let atoms = &owner.atoms;
    let (plain, html) = match crate::rich_text::render(text) {
        Some(rich) => (rich.plain, Some(rich_html(&rich.html))),
        None => (text.to_owned(), None),
    };
    let mut data: Vec<(Atom, Vec<u8>)> = html.map(|html| (atoms.html, html.into_bytes())).into_iter().collect();
    // UTF8_STRING, text/plain;charset=utf-8, STRING, TEXT
    for target in &atoms.saved[..4] {
        data.push((*target, plain.clone().into_bytes()));
    }
    data
}

/// Linux apps read plain HTML, without the Windows clipboard header.
fn rich_html(windows_html: &str) -> String {
    let start = windows_html.find("<html>").unwrap_or(0);
    windows_html[start..].trim_end_matches('\0').to_owned()
}

pub fn get_clipboard_text() -> Option<String> {
    let reader = reader()?;
    reader.text(reader.atoms.clipboard)
}

pub fn set_clipboard_text(text: &str) -> bool {
    let Some(owner) = owner() else { return false };
    let data = owner.atoms.saved[..4]
        .iter()
        .map(|target| (*target, text.as_bytes().to_vec()))
        .collect();
    owner.offer(data, 0)
}

/// Copies a refinement with the same formats used for in-place replacement.
pub fn copy_refinement(text: &str) -> bool {
    owner().is_some_and(|owner| owner.offer(refinement_data(text), 0))
}

/// The editor usually asks within milliseconds; a busy one may need longer.
/// Without a request by then, the paste did not happen.
const FIRST_READ: Duration = Duration::from_secs(3);
/// An editor reads one format after another; it is done once it has been
/// quiet this long.
const QUIET: Duration = Duration::from_millis(250);

/// Pastes `new_text` into the target window. Returns false when it could
/// not be sent. Otherwise `done` later learns whether the editor read the
/// result. When it did, `restore` goes back on the clipboard; when not, the
/// result stays there for Ctrl+V. `restore` is taken only when the paste
/// was sent.
pub fn replace_selection_in_target(
    target_window: isize,
    new_text: &str,
    restore: &mut Option<ClipboardSnapshot>,
    done: Box<dyn FnOnce(bool) + Send>,
) -> bool {
    let target = target_window as Window;
    let Some(owner) = owner() else { return false };
    if target_window <= 0 || is_terminal(target) || !crate::x11::activate(target) {
        return false;
    }
    if !owner.offer(refinement_data(new_text), owner.process(target)) {
        return false;
    }
    if !crate::x11::send_ctrl(u32::from(b'v')) {
        if let Some(snapshot) = restore.as_ref() {
            snapshot.restore();
        }
        return false;
    }
    let restore = restore.take();
    std::thread::spawn(move || done(wait_for_paste(restore.as_ref())));
    true
}

/// Waits until the editor has read the result, then puts `restore` back.
/// Returns whether the editor read it.
fn wait_for_paste(restore: Option<&ClipboardSnapshot>) -> bool {
    let started = Instant::now();
    let mut shared = SHARED.lock().unwrap();
    loop {
        let Some(offer) = shared.offer.as_mut() else {
            // Something else was copied meanwhile; leave it.
            return true;
        };
        match offer.last_read {
            Some(last) if last.elapsed() >= QUIET => {
                drop(shared);
                if let Some(restore) = restore {
                    restore.restore();
                }
                return true;
            }
            Some(last) => {
                shared = CHANGED.wait_timeout(shared, QUIET - last.elapsed()).unwrap().0;
            }
            None => {
                let Some(left) = FIRST_READ.checked_sub(started.elapsed()) else {
                    // No paste happened: the result stays for Ctrl+V,
                    // readable by any app from now on.
                    offer.target_process = 0;
                    return false;
                };
                shared = CHANGED.wait_timeout(shared, left).unwrap().0;
            }
        }
    }
}

pub fn undo_in_target(target_window: isize) -> bool {
    target_window > 0
        && crate::x11::activate(target_window as u32)
        && crate::x11::send_ctrl(u32::from(b'z'))
}
