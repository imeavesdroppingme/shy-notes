mod mouse;
mod permissions;
mod persist;

use interaction_core::{
    capture_center, DesktopLayout, InteractionCommand, InteractionController, MonitorInfo,
    WidgetPose,
};
use mouse::MouseTracker;
use parking_lot::Mutex;
use persist::{
    contrasting_ink, contrasting_surface, save_state, AppStateSnapshot, NoteMeta, NoteSummary,
    PoseDto, UserPrefs,
};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, RunEvent, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

fn debug_log(msg: impl AsRef<str>) {
    let text = msg.as_ref();
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let line = format!("[{stamp}] {text}");
    let debug = std::env::var_os("SHY_NOTES_DEBUG").is_some();
    if debug {
        eprintln!("[shy-notes] {text}");
    }
    // File log only while debugging — the mouse loop used to append ~1 line/sec forever
    // (tens of MB on disk and needless I/O every tick).
    if !debug {
        return;
    }
    if let Some(path) = log_file_path() {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "{line}");
        }
    }
}

fn log_file_path() -> Option<std::path::PathBuf> {
    let dir = dirs::data_local_dir()?.join("com.imeavesdropping.shy-notes");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join("shy-notes.log"))
}

/// Drop oversized debug logs from older builds (mouse sampling was always-on).
fn trim_stale_debug_log() {
    let Some(path) = log_file_path() else {
        return;
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        return;
    };
    const MAX_BYTES: u64 = 512 * 1024;
    if meta.len() > MAX_BYTES {
        let _ = std::fs::remove_file(&path);
    }
}

/// Native menu items whose label tracks app state.
struct NativeMenus {
    visibility_tray: MenuItem<tauri::Wry>,
    visibility_app: MenuItem<tauri::Wry>,
    pin_tray: MenuItem<tauri::Wry>,
    pin_app: MenuItem<tauri::Wry>,
}

/// Filled during setup once native menus exist.
type MenuHandle = Arc<Mutex<Option<NativeMenus>>>;

/// Menu label for the action the Pin item will perform next.
fn pin_menu_label(pinned: bool) -> &'static str {
    if pinned {
        "Unpin"
    } else {
        "Pin"
    }
}

/// Keep native Pin/Unpin labels and the webview in step with the pinned state.
fn sync_pin_ui(app: &AppHandle, menus: &MenuHandle, pinned: bool) {
    let label = pin_menu_label(pinned);
    if let Some(m) = menus.lock().as_ref() {
        let _ = m.pin_tray.set_text(label);
        let _ = m.pin_app.set_text(label);
    }
    let _ = app.emit("pinned-changed", pinned);
}

fn sync_visibility_ui(app: &AppHandle, menus: &MenuHandle, concealed: bool) {
    let label = if concealed {
        "Show note"
    } else {
        "Hide note"
    };
    if let Some(m) = menus.lock().as_ref() {
        let _ = m.visibility_tray.set_text(label);
        let _ = m.visibility_app.set_text(label);
    }
    let _ = app.emit("visibility-changed", !concealed);
    debug_log(format!(
        "visibility -> {}",
        if concealed { "concealed" } else { "visible" }
    ));
}

#[derive(Debug, Clone, Serialize)]
struct InitialStateDto {
    version: u32,
    pose: PoseDto,
    pinned: bool,
    prefs: UserPrefs,
    notes: Vec<NoteSummary>,
    active_note_id: String,
    text: String,
    note: NoteMeta,
}

#[derive(Debug, Clone, Serialize)]
struct ActiveNoteDto {
    notes: Vec<NoteSummary>,
    active_note_id: String,
    text: String,
    note: NoteMeta,
}

fn dto_from_snapshot(snap: &AppStateSnapshot) -> InitialStateDto {
    let active = snap.active_note();
    InitialStateDto {
        version: snap.version,
        pose: snap.pose.clone(),
        pinned: snap.pinned,
        prefs: snap.prefs.clone(),
        notes: snap.summaries(),
        active_note_id: snap.active_note_id.clone(),
        text: active.text.clone(),
        note: active.meta.clone(),
    }
}

fn active_dto_from_snapshot(snap: &AppStateSnapshot) -> ActiveNoteDto {
    let active = snap.active_note();
    ActiveNoteDto {
        notes: snap.summaries(),
        active_note_id: snap.active_note_id.clone(),
        text: active.text.clone(),
        note: active.meta.clone(),
    }
}

fn emit_active_note(app: &AppHandle, snap: &AppStateSnapshot) {
    let _ = app.emit("active-note", active_dto_from_snapshot(snap));
}

fn apply_autostart(app: &AppHandle, enabled: bool) {
    // LaunchAgent I/O can stall the invoke thread on macOS — never block UI on it.
    let app = app.clone();
    std::thread::spawn(move || {
        use tauri_plugin_autostart::ManagerExt;
        let manager = app.autolaunch();
        let _ = if enabled {
            manager.enable()
        } else {
            manager.disable()
        };
    });
}

struct AppInner {
    controller: InteractionController,
    snapshot: AppStateSnapshot,
    permission_prompted: bool,
    /// Own hide tracking — macOS `is_visible` after `hide()` is unreliable for tray restore.
    main_concealed: bool,
    /// File/text drag is over the main window — keep the note still for drop.
    drop_hover: bool,
}

type SharedState = Arc<Mutex<AppInner>>;

/// Desktop layout in the same units as the window pose and mouse samples.
///
/// macOS: tao reports each monitor as *its own* points × *its own* backing scale, while
/// window positions and our mouse samples are points × the *window's* scale. With mixed
/// scales (Retina laptop + 1× externals) those spaces disagree — monitors overlap or leave
/// gaps, so anchor targets land off-screen and clamping pins the note in place. Rebase
/// every monitor onto the window's scale so all three share one space.
fn build_layout(window: &WebviewWindow) -> DesktopLayout {
    #[cfg(target_os = "macos")]
    let unit = window.scale_factor().unwrap_or(1.0);
    let mut monitors = Vec::new();
    if let Ok(list) = window.available_monitors() {
        for (i, m) in list.iter().enumerate() {
            let pos = m.position();
            let size = m.size();
            let area = m.work_area();
            #[cfg(target_os = "macos")]
            let (k, scale) = (unit / m.scale_factor(), unit);
            #[cfg(not(target_os = "macos"))]
            let (k, scale) = (1.0, m.scale_factor());
            monitors.push(MonitorInfo {
                id: format!("m{i}"),
                x: pos.x as f64 * k,
                y: pos.y as f64 * k,
                w: size.width as f64 * k,
                h: size.height as f64 * k,
                scale,
                work: Some((
                    area.position.x as f64 * k,
                    area.position.y as f64 * k,
                    area.size.width as f64 * k,
                    area.size.height as f64 * k,
                )),
            });
        }
    }
    if monitors.is_empty() {
        monitors.push(MonitorInfo {
            id: "primary".into(),
            x: 0.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
            scale: 1.0,
            work: None,
        });
    }
    DesktopLayout { monitors }
}

fn apply_pose(window: &WebviewWindow, pose: &WidgetPose) {
    let _ = window.set_position(PhysicalPosition::new(pose.x as i32, pose.y as i32));
    let _ = window.set_size(PhysicalSize::new(pose.w as u32, pose.h as u32));
}

fn sync_pose_into_snapshot(inner: &mut AppInner) {
    inner.snapshot.pose = PoseDto {
        x: inner.controller.pose.x,
        y: inner.controller.pose.y,
        w: inner.controller.pose.w,
        h: inner.controller.pose.h,
    };
    inner.snapshot.pinned = inner.controller.pose.pinned;
}

fn persist_from_controller(inner: &mut AppInner) {
    sync_pose_into_snapshot(inner);
    persist_snapshot_async(inner.snapshot.clone());
}

fn persist_from_controller_blocking(inner: &mut AppInner) {
    sync_pose_into_snapshot(inner);
    let _ = save_state(&inner.snapshot);
}

fn persist_snapshot_async(snapshot: AppStateSnapshot) {
    // One long-lived worker; drain to the latest snapshot so typing cannot spawn threads.
    static TX: OnceLock<mpsc::Sender<AppStateSnapshot>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<AppStateSnapshot>();
        std::thread::spawn(move || {
            while let Ok(mut snap) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    snap = newer;
                }
                let _ = save_state(&snap);
            }
        });
        tx
    });
    let _ = tx.send(snapshot);
}

fn apply_commands(
    window: &WebviewWindow,
    app: &AppHandle,
    cmds: &[InteractionCommand],
    show_glow: bool,
    last_set_pose: &mut Option<(i32, i32)>,
) {
    for cmd in cmds {
        match cmd {
            InteractionCommand::Noop | InteractionCommand::SuppressRepulsion => {}
            InteractionCommand::SetPose { x, y } => {
                let nx = *x as i32;
                let ny = *y as i32;
                // Skip no-op moves — set_position every tick churns AppKit/WebKit memory.
                if *last_set_pose != Some((nx, ny)) {
                    let _ = window.set_position(PhysicalPosition::new(nx, ny));
                    *last_set_pose = Some((nx, ny));
                }
            }
            InteractionCommand::SetVisual { pre_capture, glow } => {
                let glow = if show_glow { *glow } else { 0.0 };
                let _ = app.emit(
                    "visual-hints",
                    serde_json::json!({
                        "preCapture": *pre_capture && show_glow,
                        "glow": glow
                    }),
                );
            }
            InteractionCommand::RequestFocus => {
                if !window.is_focused().unwrap_or(false) {
                    let _ = window.set_focus();
                }
                let _ = app.emit("request-focus", ());
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Suppresses rapid hide/show flip-flops from tray Click+DoubleClick pairs.
static VISIBILITY_GUARD_MS: AtomicU64 = AtomicU64::new(0);

fn visibility_guard_ok() -> bool {
    let now = now_ms();
    let prev = VISIBILITY_GUARD_MS.load(Ordering::SeqCst);
    if now.saturating_sub(prev) < 400 {
        debug_log("visibility event ignored (debounce)");
        return false;
    }
    VISIBILITY_GUARD_MS.store(now, Ordering::SeqCst);
    true
}

fn show_main_window(app: &AppHandle, state: &SharedState, menus: &MenuHandle) {
    let pose = {
        let mut inner = state.lock();
        inner.main_concealed = false;
        inner.controller.pose
    };
    sync_visibility_ui(app, menus, false);
    debug_log("show_main_window");

    #[cfg(target_os = "macos")]
    {
        let _ = app.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        apply_pose(&window, &pose);
        let _ = window.unminimize();
        let _ = window.set_always_on_top(false);
        let _ = window.show();
        let _ = window.set_always_on_top(true);
        let _ = window.set_focus();
        #[cfg(target_os = "macos")]
        {
            // Second focus after show — tray activation without a menu can leave the
            // window visible but not key on the first pass.
            let _ = window.set_focus();
        }
    }
}

/// Copy the main window's real bounds into the controller (and disk).
/// The mouse loop normally keeps the pose current, but it is idle without Accessibility
/// and can lag a manual move/resize — show would then restore a stale pose.
fn capture_main_bounds(app: &AppHandle, state: &SharedState) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    // Window APIs outside the state lock (see the mouse loop).
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.outer_size()) else {
        return;
    };
    if size.width == 0 || size.height == 0 {
        return;
    }
    let mut inner = state.lock();
    inner.controller.sync_outer_pose(
        pos.x as f64,
        pos.y as f64,
        size.width as f64,
        size.height as f64,
    );
    persist_from_controller(&mut inner);
}

fn hide_main_window(app: &AppHandle, state: &SharedState, menus: &MenuHandle) {
    if !state.lock().main_concealed {
        capture_main_bounds(app, state);
    }
    state.lock().main_concealed = true;
    sync_visibility_ui(app, menus, true);
    debug_log("hide_main_window");
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.set_always_on_top(false);
        if let Err(e) = window.hide() {
            debug_log(format!("hide_main_window hide() error: {e}"));
        }
    } else {
        debug_log("hide_main_window: main window missing");
    }
}

fn toggle_visibility(app: &AppHandle, state: &SharedState, menus: &MenuHandle) {
    if !visibility_guard_ok() {
        return;
    }
    let concealed = state.lock().main_concealed;
    if concealed {
        show_main_window(app, state, menus);
    } else {
        hide_main_window(app, state, menus);
    }
}

/// macOS: AppKit opens `NSStatusItem.menu` on *left* click whenever it is set, ignoring
/// `show_menu_on_left_click(false)`. Keep the menu only in tray-icon's private storage and
/// clear the status-item binding; popup temporarily re-attaches for right-click.
#[cfg(target_os = "macos")]
fn macos_detach_tray_status_menu(tray: &tauri::tray::TrayIcon) {
    let _ = tray.with_inner_tray_icon(|inner| {
        // Built-in right-click path uses performClick with a permanently attached menu —
        // we handle right-click ourselves after detaching.
        inner.set_show_menu_on_right_click(false);
        if let Some(item) = inner.ns_status_item() {
            item.setMenu(None);
        }
    });
}

#[cfg(target_os = "macos")]
fn macos_popup_tray_menu(tray: &tauri::tray::TrayIcon, menu: &tauri::menu::Menu<tauri::Wry>) {
    // Re-attach so performClick has a menu, then detach again (same pattern as tray-icon master).
    let _ = tray.set_menu(Some(menu.clone()));
    let _ = tray.with_inner_tray_icon(|inner| {
        inner.show_menu();
        if let Some(item) = inner.ns_status_item() {
            item.setMenu(None);
        }
    });
}

/// Dock reopen / non-toggle reveal: always show and focus (never hide).
fn tray_reveal(app: &AppHandle, state: &SharedState, menus: &MenuHandle) {
    let concealed = state.lock().main_concealed;
    if concealed {
        show_main_window(app, state, menus);
        return;
    }
    debug_log("tray reveal → focus existing window");
    #[cfg(target_os = "macos")]
    {
        let _ = app.show();
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        // always_on_top bounce helps macOS raise the window when activated from the tray
        // without a menu click (show_menu_on_left_click=false).
        let _ = window.set_always_on_top(false);
        let _ = window.set_always_on_top(true);
        let _ = window.set_focus();
    }
}

/// Gap from the work-area corner after a reset, in logical px.
const RESET_MARGIN: f64 = 80.0;
/// Mirrors `minWidth` / `minHeight` in tauri.conf.json, in logical px.
const MIN_NOTE_W: f64 = 180.0;
const MIN_NOTE_H: f64 = 120.0;

/// Where "Reset position" puts the note: `RESET_MARGIN` from the top-left of the work
/// area (screen minus menu bar / Dock / taskbar). If the note would not fit there, it is
/// resized to half the work area. All values in physical px; `work` is (x, y, w, h).
fn reset_rect(work: (f64, f64, f64, f64), scale: f64, size: (f64, f64)) -> (f64, f64, f64, f64) {
    let (wx, wy, ww, wh) = work;
    let margin = RESET_MARGIN * scale;
    let (mut w, mut h) = size;
    if w > ww - 2.0 * margin || h > wh - 2.0 * margin {
        w = (ww * 0.5).max(MIN_NOTE_W * scale);
        h = (wh * 0.5).max(MIN_NOTE_H * scale);
    }
    // Small screens: keep the margin only where there is room for it.
    let x = wx + margin.min((ww - w).max(0.0));
    let y = wy + margin.min((wh - h).max(0.0));
    (x.round(), y.round(), w.round(), h.round())
}

fn reset_position(app: &AppHandle, state: &SharedState) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    // The screen the note is on (closest one if it drifted off-screen), else the primary.
    let monitor = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten());
    let layout = build_layout(&window);
    let mut inner = state.lock();
    inner.controller.set_layout(layout);
    let mut pose = inner.controller.pose;
    if let Some(m) = monitor {
        let area = m.work_area();
        let work = (
            area.position.x as f64,
            area.position.y as f64,
            area.size.width as f64,
            area.size.height as f64,
        );
        let (x, y, w, h) = reset_rect(work, m.scale_factor(), (pose.w, pose.h));
        pose.x = x;
        pose.y = y;
        pose.w = w;
        pose.h = h;
    } else {
        pose.x = 80.0;
        pose.y = 80.0;
    }
    pose = interaction_core::clamp_pose_to_layout(&pose, &inner.controller.layout);
    debug_log(format!(
        "reset position → {}x{} at ({}, {})",
        pose.w, pose.h, pose.x, pose.y
    ));
    inner.controller.pose = pose;
    apply_pose(&window, &pose);
    persist_from_controller(&mut inner);
}

#[tauri::command]
fn reset_note_position(app: AppHandle, state: tauri::State<'_, SharedState>) {
    reset_position(&app, &state);
}

fn open_settings_window(app: &AppHandle) -> Result<(), String> {
    // Serialize create/focus so double-clicks cannot build two "settings" labels.
    static GATE: Mutex<()> = Mutex::new(());
    let _gate = GATE.lock();

    if let Some(existing) = app.get_webview_window("settings") {
        debug_log("open_settings: reuse existing window");
        let was_visible = existing.is_visible().unwrap_or(false);
        let _ = existing.set_always_on_top(true);
        position_beside_note(app, &existing);
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        if !was_visible {
            let _ = existing.eval("window.location.reload()");
        }
        return Ok(());
    }

    debug_log("open_settings: creating window");
    create_overlay_window(
        app,
        "settings",
        "settings.html",
        "Shy notes — Settings",
        440.0,
        560.0,
        true,
    )
}

fn open_about_window(app: &AppHandle) -> Result<(), String> {
    static GATE: Mutex<()> = Mutex::new(());
    let _gate = GATE.lock();

    if let Some(existing) = app.get_webview_window("about") {
        debug_log("open_about: reuse existing window");
        let _ = existing.set_always_on_top(true);
        position_beside_note(app, &existing);
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }

    debug_log("open_about: creating window");
    create_overlay_window(
        app,
        "about",
        "about.html",
        "Shy notes — About",
        400.0,
        420.0,
        false,
    )
}

/// Build a secondary window. On Windows, `WebviewWindowBuilder::build` must not run on the
/// UI / invoke thread or the whole app deadlocks (WebView2).
fn create_overlay_window(
    app: &AppHandle,
    label: &str,
    page: &str,
    title: &str,
    width: f64,
    height: f64,
    resizable: bool,
) -> Result<(), String> {
    let app = app.clone();
    let label = label.to_string();
    let page = page.to_string();
    let title = title.to_string();

    let build = move || -> Result<(), String> {
        let mut builder = WebviewWindowBuilder::new(
            &app,
            &label,
            WebviewUrl::App(page.into()),
        )
        .title(title)
        .inner_size(width, height)
        .always_on_top(true)
        .visible(false);
        if resizable {
            builder = builder.min_inner_size(360.0, 420.0).resizable(true);
        } else {
            builder = builder.resizable(false);
        }
        let window = builder.build().map_err(|e| e.to_string())?;
        position_beside_note(&app, &window);
        let _ = window.show();
        let _ = window.set_focus();
        debug_log(format!("overlay window `{label}` shown"));
        Ok(())
    };

    #[cfg(target_os = "windows")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(build());
        });
        return rx
            .recv()
            .map_err(|e| format!("window create thread: {e}"))
            .and_then(|r| r);
    }

    #[cfg(not(target_os = "windows"))]
    {
        build()
    }
}

/// Windows deadlocks if a secondary WebView is created on the UI/command thread.
fn spawn_open_settings(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = open_settings_window(&app) {
            debug_log(format!("open_settings failed: {e}"));
        }
    });
}

fn spawn_open_about(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = open_about_window(&app) {
            debug_log(format!("open_about failed: {e}"));
        }
    });
}

/// True when Settings or About is visible — note should stay put.
fn overlay_blocks_repulsion(app: &AppHandle) -> bool {
    for label in ["settings", "about"] {
        if let Some(w) = app.get_webview_window(label) {
            if w.is_visible().unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

#[tauri::command]
fn set_drop_hover(active: bool, state: tauri::State<'_, SharedState>) {
    state.lock().drop_hover = active;
}

#[tauri::command]
fn frontend_log(message: String) {
    debug_log(format!("ui: {message}"));
}

fn position_beside_note(app: &AppHandle, window: &WebviewWindow) {
    let Some(main) = app.get_webview_window("main") else {
        return;
    };
    let Ok(pos) = main.outer_position() else {
        return;
    };
    let Ok(size) = main.outer_size() else {
        return;
    };
    let Ok(s_size) = window.outer_size() else {
        return;
    };
    let gap = 20i32;
    let mut x = pos.x + size.width as i32 + gap;
    let mut y = pos.y;

    if let Ok(Some(mon)) = main.current_monitor() {
        let mpos = mon.position();
        let msize = mon.size();
        let right_limit = mpos.x + msize.width as i32 - s_size.width as i32 - 12;
        if x > right_limit {
            x = pos.x - s_size.width as i32 - gap;
        }
        if x < mpos.x + 8 {
            x = mpos.x + 8;
        }
        let bottom_limit = mpos.y + msize.height as i32 - s_size.height as i32 - 12;
        if y > bottom_limit {
            y = bottom_limit.max(mpos.y + 8);
        }
        if y < mpos.y + 8 {
            y = mpos.y + 8;
        }
    }

    let _ = window.set_position(PhysicalPosition::new(x, y));
}

#[tauri::command]
fn get_initial_state(state: tauri::State<'_, SharedState>) -> InitialStateDto {
    let mut inner = state.lock();
    inner.snapshot.ensure_active();
    dto_from_snapshot(&inner.snapshot)
}

#[tauri::command]
fn save_text(text: String, state: tauri::State<'_, SharedState>, app: AppHandle) -> Result<(), String> {
    let (snapshot, label_changed) = {
        let mut inner = state.lock();
        inner.snapshot.ensure_active();
        let note = inner.snapshot.active_note_mut();
        if note.text == text {
            return Ok(());
        }
        let old_label = note.label();
        note.text = text;
        // Throttle metadata churn: bump updated_at at most every ~5s while typing.
        let should_touch = match chrono::DateTime::parse_from_rfc3339(&note.meta.updated_at) {
            Ok(prev) => {
                let prev_utc = prev.with_timezone(&chrono::Utc);
                (chrono::Utc::now() - prev_utc).num_seconds() >= 5
            }
            Err(_) => true,
        };
        if should_touch {
            inner.snapshot.touch_updated();
        }
        let new_label = inner.snapshot.active_note().label();
        (inner.snapshot.clone(), old_label != new_label)
    };
    persist_snapshot_async(snapshot.clone());
    if label_changed {
        emit_active_note(&app, &snapshot);
    }
    Ok(())
}

#[tauri::command]
fn list_notes(state: tauri::State<'_, SharedState>) -> Vec<NoteSummary> {
    state.lock().snapshot.summaries()
}

#[tauri::command]
fn switch_note(
    id: String,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<ActiveNoteDto, String> {
    let dto = {
        let mut inner = state.lock();
        if !inner.snapshot.switch_note(&id) {
            return Err("note not found".into());
        }
        persist_from_controller(&mut inner);
        active_dto_from_snapshot(&inner.snapshot)
    };
    let _ = app.emit("active-note", &dto);
    Ok(dto)
}

#[tauri::command]
fn create_note(state: tauri::State<'_, SharedState>, app: AppHandle) -> Result<ActiveNoteDto, String> {
    let dto = {
        let mut inner = state.lock();
        inner.snapshot.create_note();
        persist_from_controller(&mut inner);
        active_dto_from_snapshot(&inner.snapshot)
    };
    let _ = app.emit("active-note", &dto);
    Ok(dto)
}

#[tauri::command]
fn hide_window(
    app: AppHandle,
    state: tauri::State<'_, SharedState>,
    menus: tauri::State<'_, MenuHandle>,
) {
    hide_main_window(&app, &state, &menus);
}

#[tauri::command]
fn show_window(
    app: AppHandle,
    state: tauri::State<'_, SharedState>,
    menus: tauri::State<'_, MenuHandle>,
) {
    show_main_window(&app, &state, &menus);
}

#[tauri::command]
fn toggle_window_visibility(
    app: AppHandle,
    state: tauri::State<'_, SharedState>,
    menus: tauri::State<'_, MenuHandle>,
) {
    toggle_visibility(&app, &state, &menus);
}

#[tauri::command]
fn set_pinned(
    pinned: bool,
    state: tauri::State<'_, SharedState>,
    menus: tauri::State<'_, MenuHandle>,
    app: AppHandle,
) -> bool {
    debug_log(format!("set_pinned({pinned}) enter"));
    let started = std::time::Instant::now();
    let snapshot = {
        let mut inner = state.lock();
        debug_log(format!(
            "set_pinned got lock in {}ms",
            started.elapsed().as_millis()
        ));
        inner.controller.set_pinned(pinned);
        inner.snapshot.pinned = pinned;
        sync_pose_into_snapshot(&mut inner);
        inner.snapshot.clone()
    };
    debug_log(format!(
        "set_pinned released lock after {}ms",
        started.elapsed().as_millis()
    ));
    persist_snapshot_async(snapshot);
    sync_pin_ui(&app, &menus, pinned);
    debug_log("set_pinned done");
    pinned
}

#[tauri::command]
fn get_pinned(state: tauri::State<'_, SharedState>) -> bool {
    state.lock().controller.pose.pinned
}

#[tauri::command]
fn begin_drag(state: tauri::State<'_, SharedState>) {
    state.lock().controller.begin_drag();
}

#[tauri::command]
fn end_drag(state: tauri::State<'_, SharedState>, app: AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let mut inner = state.lock();
        if let Ok(pos) = window.outer_position() {
            inner.controller.end_drag(pos.x as f64, pos.y as f64);
        }
        persist_from_controller(&mut inner);
    }
}

#[tauri::command]
fn notify_resized(w: f64, h: f64, state: tauri::State<'_, SharedState>) {
    let mut inner = state.lock();
    inner.controller.set_size(w, h);
    persist_from_controller(&mut inner);
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccessibilityStatus {
    trusted: bool,
    executable: String,
}

#[tauri::command]
fn check_accessibility() -> bool {
    permissions::is_accessibility_trusted(false)
}

#[tauri::command]
fn get_accessibility_status() -> AccessibilityStatus {
    AccessibilityStatus {
        trusted: permissions::is_accessibility_trusted(false),
        executable: permissions::current_exe_display(),
    }
}

#[tauri::command]
fn request_accessibility() -> AccessibilityStatus {
    // System prompt must run for *this* process (dev binary ≠ installed .app).
    let trusted = permissions::is_accessibility_trusted(true);
    debug_log(format!(
        "request_accessibility → trusted={trusted} exe={}",
        permissions::current_exe_display()
    ));
    AccessibilityStatus {
        trusted,
        executable: permissions::current_exe_display(),
    }
}

#[tauri::command]
fn open_accessibility_settings() {
    permissions::open_accessibility_settings();
}

#[tauri::command]
fn quit_app(app: AppHandle, state: tauri::State<'_, SharedState>) {
    if !state.lock().main_concealed {
        capture_main_bounds(&app, &state);
    }
    {
        let mut inner = state.lock();
        persist_from_controller_blocking(&mut inner);
    }
    app.exit(0);
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NoteSettingsPatch {
    title: Option<String>,
    background: String,
    foreground: String,
    font_size: f64,
}

#[tauri::command]
fn save_settings(
    prefs: UserPrefs,
    note: NoteSettingsPatch,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<(), String> {
    let (saved_prefs, snap) = {
        let mut inner = state.lock();
        inner.snapshot.prefs = prefs;
        inner.snapshot.prefs.tab_size = inner.snapshot.prefs.tab_size.clamp(2, 8);
        inner.controller.params = inner.snapshot.prefs.to_interaction_params();

        let meta = &mut inner.snapshot.active_note_mut().meta;
        meta.title = note
            .title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let bg = note.background.trim().to_string();
        let fg = note.foreground.trim().to_string();
        meta.background = bg.clone();
        meta.foreground = fg.clone();
        if !bg.is_empty() && meta.foreground.is_empty() {
            if let Some(ink) = contrasting_ink(&bg) {
                meta.foreground = ink;
            }
        } else if !fg.is_empty() && meta.background.is_empty() {
            if let Some(surface) = contrasting_surface(&fg) {
                meta.background = surface;
            }
        }
        meta.font_size = note.font_size.clamp(10.0, 28.0);
        inner.snapshot.touch_updated();
        persist_from_controller(&mut inner);
        (
            inner.snapshot.prefs.clone(),
            inner.snapshot.clone(),
        )
    };
    apply_autostart(&app, saved_prefs.open_at_startup);
    let _ = app.emit("prefs-changed", &saved_prefs);
    emit_active_note(&app, &snap);
    Ok(())
}

#[tauri::command]
fn hide_settings_window(app: AppHandle) -> Result<(), String> {
    if let Some(settings) = app.get_webview_window("settings") {
        let _ = settings.hide();
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct AppInfo {
    version: String,
    build_date: String,
    /// True on a Linux Wayland session — evasion needs global mouse + free move (X11).
    linux_wayland: bool,
}

fn is_linux_wayland() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("WAYLAND_DISPLAY").is_some()
            && std::env::var("XDG_SESSION_TYPE")
                .map(|s| s.eq_ignore_ascii_case("wayland"))
                .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[tauri::command]
fn get_app_info() -> AppInfo {
    AppInfo {
        version: format!("v{}", env!("CARGO_PKG_VERSION")),
        build_date: env!("SHY_NOTES_BUILD_DATE").to_string(),
        linux_wayland: is_linux_wayland(),
    }
}

#[tauri::command]
async fn open_settings(app: AppHandle) -> Result<(), String> {
    // Must be async on Windows — sync WebviewWindowBuilder::build deadlocks WebView2.
    open_settings_window(&app)
}

#[tauri::command]
async fn open_about(app: AppHandle) -> Result<(), String> {
    open_about_window(&app)
}

#[tauri::command]
fn get_prefs(state: tauri::State<'_, SharedState>) -> UserPrefs {
    state.lock().snapshot.prefs.clone()
}

#[tauri::command]
fn set_prefs(
    prefs: UserPrefs,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<UserPrefs, String> {
    let saved = {
        let mut inner = state.lock();
        inner.snapshot.prefs = prefs;
        inner.snapshot.prefs.tab_size = inner.snapshot.prefs.tab_size.clamp(2, 8);
        inner.controller.params = inner.snapshot.prefs.to_interaction_params();
        persist_from_controller(&mut inner);
        inner.snapshot.prefs.clone()
    };
    apply_autostart(&app, saved.open_at_startup);
    let _ = app.emit("prefs-changed", &saved);
    Ok(saved)
}

#[tauri::command]
fn get_note_meta(state: tauri::State<'_, SharedState>) -> NoteMeta {
    state.lock().snapshot.active_note().meta.clone()
}

#[tauri::command]
fn set_note_title(
    title: Option<String>,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<NoteMeta, String> {
    let (note, snap) = {
        let mut inner = state.lock();
        let cleaned = title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        inner.snapshot.active_note_mut().meta.title = cleaned;
        inner.snapshot.touch_updated();
        persist_from_controller(&mut inner);
        (
            inner.snapshot.active_note().meta.clone(),
            inner.snapshot.clone(),
        )
    };
    emit_active_note(&app, &snap);
    Ok(note)
}

#[tauri::command]
fn set_note_background(
    background: String,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<NoteMeta, String> {
    let (note, snap) = {
        let mut inner = state.lock();
        let meta = &mut inner.snapshot.active_note_mut().meta;
        let bg = background.trim().to_string();
        meta.background = bg.clone();
        // Auto-pair ink only when the user has not chosen a custom foreground yet.
        if !bg.is_empty() && meta.foreground.trim().is_empty() {
            if let Some(ink) = contrasting_ink(&bg) {
                meta.foreground = ink;
            }
        }
        inner.snapshot.touch_updated();
        persist_from_controller(&mut inner);
        (
            inner.snapshot.active_note().meta.clone(),
            inner.snapshot.clone(),
        )
    };
    emit_active_note(&app, &snap);
    Ok(note)
}

#[tauri::command]
fn set_note_foreground(
    foreground: String,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<NoteMeta, String> {
    let (note, snap) = {
        let mut inner = state.lock();
        let meta = &mut inner.snapshot.active_note_mut().meta;
        let fg = foreground.trim().to_string();
        meta.foreground = fg.clone();
        // Auto-pair surface only when the user has not chosen a custom background yet.
        if !fg.is_empty() && meta.background.trim().is_empty() {
            if let Some(surface) = contrasting_surface(&fg) {
                meta.background = surface;
            }
        }
        inner.snapshot.touch_updated();
        persist_from_controller(&mut inner);
        (
            inner.snapshot.active_note().meta.clone(),
            inner.snapshot.clone(),
        )
    };
    emit_active_note(&app, &snap);
    Ok(note)
}

#[tauri::command]
fn set_note_font_size(
    font_size: f64,
    state: tauri::State<'_, SharedState>,
    app: AppHandle,
) -> Result<NoteMeta, String> {
    let (note, snap) = {
        let mut inner = state.lock();
        inner.snapshot.active_note_mut().meta.font_size = font_size.clamp(10.0, 28.0);
        inner.snapshot.touch_updated();
        persist_from_controller(&mut inner);
        (
            inner.snapshot.active_note().meta.clone(),
            inner.snapshot.clone(),
        )
    };
    emit_active_note(&app, &snap);
    Ok(note)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let snapshot = persist::load_state();
    let pose = snapshot.to_pose();
    let params = snapshot.prefs.to_interaction_params();
    let controller =
        InteractionController::new(pose, DesktopLayout::default(), params);

    let shared: SharedState = Arc::new(Mutex::new(AppInner {
        controller,
        snapshot,
        permission_prompted: false,
        main_concealed: false,
        drop_hover: false,
    }));

    let shared_for_setup = shared.clone();
    let menus: MenuHandle = Arc::new(Mutex::new(None));
    let menus_for_setup = menus.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(shared.clone())
        .manage(menus.clone())
        .invoke_handler(tauri::generate_handler![
            get_initial_state,
            save_text,
            set_pinned,
            get_pinned,
            begin_drag,
            end_drag,
            notify_resized,
            check_accessibility,
            get_accessibility_status,
            request_accessibility,
            open_accessibility_settings,
            quit_app,
            hide_window,
            show_window,
            toggle_window_visibility,
            open_settings,
            open_about,
            get_app_info,
            hide_settings_window,
            save_settings,
            get_prefs,
            set_prefs,
            get_note_meta,
            set_note_title,
            set_note_background,
            set_note_foreground,
            set_note_font_size,
            reset_note_position,
            list_notes,
            switch_note,
            create_note,
            set_drop_hover,
            frontend_log,
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            trim_stale_debug_log();
            if let Some(path) = log_file_path() {
                debug_log(format!("shy-notes {} starting; log file: {}", env!("CARGO_PKG_VERSION"), path.display()));
            } else {
                debug_log(format!("shy-notes {} starting (no log file path)", env!("CARGO_PKG_VERSION")));
            }
            #[cfg(target_os = "macos")]
            {
                let exe = permissions::current_exe_display();
                let trusted = permissions::is_accessibility_trusted(false);
                debug_log(format!(
                    "macOS Accessibility trusted={trusted} exe={exe}"
                ));
                if !trusted {
                    // Prompt on the main thread for *this* binary (dev ≠ /Applications).
                    let after = permissions::is_accessibility_trusted(true);
                    debug_log(format!(
                        "macOS Accessibility prompt dismissed; trusted={after}"
                    ));
                    if !after {
                        let _ = handle.emit(
                            "accessibility-needed",
                            AccessibilityStatus {
                                trusted: false,
                                executable: exe,
                            },
                        );
                    }
                }
            }
            let window = app
                .get_webview_window("main")
                .expect("main window missing");
            let title = if is_linux_wayland() {
                "Shy notes — Wayland: evasion limited"
            } else {
                "Shy notes"
            };
            let _ = window.set_title(title);

            {
                let mut inner = shared_for_setup.lock();
                inner.snapshot.ensure_active();
                let layout = build_layout(&window);
                inner.controller.set_layout(layout);
                let pose = inner.controller.pose;
                apply_pose(&window, &pose);
                let _ = window.set_always_on_top(true);
                apply_autostart(&handle, inner.snapshot.prefs.open_at_startup);
            }

            let win_close = handle.clone();
            let state_close = shared_for_setup.clone();
            let menus_close = menus_for_setup.clone();
            window.on_window_event(move |event| {
                if let WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    hide_main_window(&win_close, &state_close, &menus_close);
                }
            });

            let pin_label = pin_menu_label(shared_for_setup.lock().controller.pose.pinned);
            let pin_i = MenuItem::with_id(app, "pin", pin_label, true, None::<&str>)?;
            let visibility_i =
                MenuItem::with_id(app, "visibility", "Hide note", true, None::<&str>)?;
            let settings_i = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let about_i = MenuItem::with_id(app, "about", "About Shy notes", true, None::<&str>)?;
            let reset_i = MenuItem::with_id(app, "reset", "Reset position", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let tray_sep = PredefinedMenuItem::separator(app)?;
            let tray_menu = Menu::with_items(
                app,
                &[
                    &visibility_i,
                    &settings_i,
                    &pin_i,
                    &reset_i,
                    &tray_sep,
                    &about_i,
                    &quit_i,
                ],
            )?;

            let app_settings =
                MenuItem::with_id(app, "app-settings", "Settings…", true, None::<&str>)?;
            let app_about =
                MenuItem::with_id(app, "app-about", "About Shy notes", true, None::<&str>)?;
            let app_visibility =
                MenuItem::with_id(app, "app-visibility", "Hide note", true, None::<&str>)?;
            let app_pin = MenuItem::with_id(app, "app-pin", pin_label, true, None::<&str>)?;
            let app_reset =
                MenuItem::with_id(app, "app-reset", "Reset position", true, None::<&str>)?;
            let sep1 = PredefinedMenuItem::separator(app)?;
            let sep2 = PredefinedMenuItem::separator(app)?;
            let app_quit = PredefinedMenuItem::quit(app, Some("Quit Shy notes"))?;
            let app_submenu = Submenu::with_items(
                app,
                "Shy notes",
                true,
                &[
                    &app_about,
                    &app_settings,
                    &sep1,
                    &app_visibility,
                    &app_pin,
                    &app_reset,
                    &sep2,
                    &app_quit,
                ],
            )?;
            // Native Edit menu wires Cmd/Ctrl+C/V/X/A (and Undo/Redo) into the webview.
            let edit_undo = PredefinedMenuItem::undo(app, None)?;
            let edit_redo = PredefinedMenuItem::redo(app, None)?;
            let edit_cut = PredefinedMenuItem::cut(app, None)?;
            let edit_copy = PredefinedMenuItem::copy(app, None)?;
            let edit_paste = PredefinedMenuItem::paste(app, None)?;
            let edit_select_all = PredefinedMenuItem::select_all(app, None)?;
            let edit_sep1 = PredefinedMenuItem::separator(app)?;
            let edit_sep2 = PredefinedMenuItem::separator(app)?;
            let edit_menu = Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &edit_undo,
                    &edit_redo,
                    &edit_sep1,
                    &edit_cut,
                    &edit_copy,
                    &edit_paste,
                    &edit_sep2,
                    &edit_select_all,
                ],
            )?;
            let app_menu = Menu::with_items(app, &[&app_submenu, &edit_menu])?;
            app.set_menu(app_menu)?;

            *menus_for_setup.lock() = Some(NativeMenus {
                visibility_tray: visibility_i,
                visibility_app: app_visibility,
                pin_tray: pin_i,
                pin_app: app_pin,
            });

            let state_menu = shared_for_setup.clone();
            let handle_menu = handle.clone();
            let menus_menu = menus_for_setup.clone();
            let on_menu = Arc::new(move |app: &AppHandle, id: &str| match id {
                "pin" | "app-pin" => {
                    debug_log("menu pin toggle");
                    let (pinned, snapshot) = {
                        let mut inner = state_menu.lock();
                        let next = !inner.controller.pose.pinned;
                        inner.controller.set_pinned(next);
                        inner.snapshot.pinned = next;
                        sync_pose_into_snapshot(&mut inner);
                        (next, inner.snapshot.clone())
                    };
                    persist_snapshot_async(snapshot);
                    sync_pin_ui(&handle_menu, &menus_menu, pinned);
                }
                "visibility" | "app-visibility" => {
                    toggle_visibility(&handle_menu, &state_menu, &menus_menu);
                }
                "settings" | "app-settings" => {
                    spawn_open_settings(app);
                }
                "about" | "app-about" => {
                    spawn_open_about(app);
                }
                "reset" | "app-reset" => reset_position(&handle_menu, &state_menu),
                "quit" => {
                    if !state_menu.lock().main_concealed {
                        capture_main_bounds(&handle_menu, &state_menu);
                    }
                    {
                        let mut inner = state_menu.lock();
                        persist_from_controller_blocking(&mut inner);
                    }
                    handle_menu.exit(0);
                }
                _ => {}
            });

            // macOS: monochrome template, tinted by the system for light/dark menu bars.
            // Elsewhere: the colour logo cropped to its tile (no padding, reads at 16px).
            #[cfg(target_os = "macos")]
            let (tray_icon, tray_is_template) =
                (tauri::include_image!("icons/tray-template.png"), true);
            #[cfg(not(target_os = "macos"))]
            let (tray_icon, tray_is_template) = (tauri::include_image!("icons/tray.png"), false);
            let state_tray = shared_for_setup.clone();
            let menus_tray = menus_for_setup.clone();
            #[cfg(target_os = "macos")]
            let tray_menu_right = tray_menu.clone();
            // Keep the tray handle alive for the process lifetime (resources table also retains it).
            let tray = TrayIconBuilder::new()
                .menu(&tray_menu)
                .tooltip("Shy notes")
                .icon(tray_icon)
                .icon_as_template(tray_is_template)
                // Left = toggle note visibility; right = context menu.
                .show_menu_on_left_click(false)
                // No `.on_menu_event` here: Tauri registers the tray's menu handler as a
                // *global* menu listener, same list as `app.on_menu_event` below. Having
                // both ran every item twice — Pin toggled on then straight back off.
                .on_tray_icon_event(move |tray, event| {
                    match event {
                        // Handle Down: on macOS, activation must run inside the user-gesture
                        // of the press (Up is often too late → window stays behind).
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Down,
                            ..
                        } => {
                            debug_log("tray left click → toggle");
                            toggle_visibility(tray.app_handle(), &state_tray, &menus_tray);
                        }
                        TrayIconEvent::Click {
                            button: MouseButton::Right,
                            button_state: MouseButtonState::Down,
                            ..
                        } => {
                            #[cfg(target_os = "macos")]
                            {
                                debug_log("tray right click → menu");
                                macos_popup_tray_menu(tray, &tray_menu_right);
                            }
                            // Windows/Linux: tray-icon shows the menu when attached.
                        }
                        // Windows: double-click pairs with Click Down — guard debounce handles it.
                        TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        } => {
                            debug_log("tray double-click → toggle");
                            toggle_visibility(tray.app_handle(), &state_tray, &menus_tray);
                        }
                        _ => {}
                    }
                })
                .build(app)?;
            #[cfg(target_os = "macos")]
            {
                macos_detach_tray_status_menu(&tray);
                debug_log("macOS tray: status-item menu detached (left click = toggle)");
            }
            // Resources table retains a clone; keep this binding for clarity.
            let _tray = tray;

            let on_menu_bar = on_menu.clone();
            // Receives both app-menu and tray-menu clicks.
            app.on_menu_event(move |app, event| {
                debug_log(format!("menu {}", event.id.as_ref()));
                on_menu_bar(app, event.id.as_ref());
            });

            let shortcut = if cfg!(target_os = "macos") {
                Shortcut::new(Some(Modifiers::SUPER | Modifiers::SHIFT), Code::Space)
            } else {
                Shortcut::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::Space)
            };
            let handle_gs = handle.clone();
            let state_gs = shared_for_setup.clone();
            let menus_gs = menus_for_setup.clone();
            app.global_shortcut().on_shortcut(shortcut, move |_app, _sc, event| {
                if event.state == ShortcutState::Pressed {
                    toggle_visibility(&handle_gs, &state_gs, &menus_gs);
                }
            })?;

            let loop_state = shared_for_setup.clone();
            let loop_handle = handle.clone();
            std::thread::spawn(move || {
                // Keep DeviceState off SharedState: on Linux it is !Send (Rc/X11).
                // Do not call DeviceState::new() — it asserts/panics without Accessibility
                // on macOS (and without X11 on Linux). Create lazily via checked_new.
                let mut mouse = MouseTracker::new();
                let mut tick: u64 = 0;
                let mut cached_layout: Option<DesktopLayout> = None;
                let mut cached_layout_unit = 0.0_f64;
                let mut last_layout_at = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(std::time::Instant::now);
                let mut last_set_pose: Option<(i32, i32)> = None;
                // Cached window outer bounds — Win32/AppKit queries are costly at 60Hz.
                let mut cached_outer: Option<(i32, i32, u32, u32)> = None;
                let mut last_outer_at = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(std::time::Instant::now);
                let mut cached_block = false;
                let mut last_block_at = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(std::time::Instant::now);
                let mut last_mouse_xy: Option<(f64, f64)> = None;
                let mut last_debug_at = std::time::Instant::now()
                    .checked_sub(Duration::from_secs(10))
                    .unwrap_or_else(std::time::Instant::now);
                // Adaptive poll: 60Hz near the note, ~10Hz when far / pinned idle,
                // slower while concealed or waiting on permissions.
                let mut sleep_ms: u64 = 16;
                const ACTIVE_MS: u64 = 16;
                const IDLE_MS: u64 = 100;
                const HIDDEN_MS: u64 = 250;
                const WAIT_MS: u64 = 500;
                #[cfg(target_os = "linux")]
                {
                    if is_linux_wayland() {
                        debug_log(
                            "Linux Wayland session detected: global mouse polling is unreliable; use an X11 session for evasion",
                        );
                    } else {
                        debug_log("Linux mouse loop starting (X11 expected)");
                    }
                }
                loop {
                    std::thread::sleep(Duration::from_millis(sleep_ms));
                    tick = tick.wrapping_add(1);
                    let Some(window) = loop_handle.get_webview_window("main") else {
                        sleep_ms = WAIT_MS;
                        continue;
                    };

                    #[cfg(target_os = "macos")]
                    {
                        let trusted = permissions::is_accessibility_trusted(false);
                        if !trusted {
                            let mut inner = loop_state.lock();
                            if !inner.permission_prompted {
                                inner.permission_prompted = true;
                                let status = AccessibilityStatus {
                                    trusted: false,
                                    executable: permissions::current_exe_display(),
                                };
                                let _ = loop_handle.emit("accessibility-needed", status.clone());
                                debug_log(format!(
                                    "macOS Accessibility not trusted for this process — enable THIS binary in Privacy settings (not only the installed .app), then fully quit and relaunch: {}",
                                    status.executable
                                ));
                            }
                            sleep_ms = WAIT_MS;
                            continue;
                        }
                    }

                    if !mouse.ensure_ready() {
                        #[cfg(target_os = "macos")]
                        {
                            let mut inner = loop_state.lock();
                            if !inner.permission_prompted {
                                inner.permission_prompted = true;
                                let status = AccessibilityStatus {
                                    trusted: false,
                                    executable: permissions::current_exe_display(),
                                };
                                let _ = loop_handle.emit("accessibility-needed", status.clone());
                                debug_log(format!(
                                    "mouse backend still unavailable after AX trust check — restart after toggling Accessibility for {}",
                                    status.executable
                                ));
                            }
                        }
                        #[cfg(target_os = "linux")]
                        if tick % 8 == 1 {
                            debug_log("mouse backend unavailable (no X display?)");
                        }
                        sleep_ms = WAIT_MS;
                        continue;
                    }

                    // Cheap pose / visibility snapshot — no window APIs under the lock.
                    let (concealed, cx, cy, influence_outer) = {
                        let inner = loop_state.lock();
                        let (cx, cy) = capture_center(&inner.controller.pose);
                        let influence_outer = inner.controller.params.influence_radius
                            + inner.controller.pose.w.max(inner.controller.pose.h) * 0.5;
                        (inner.main_concealed, cx, cy, influence_outer)
                    };

                    if concealed {
                        // Hidden to tray: nothing to flee from.
                        sleep_ms = HIDDEN_MS;
                        continue;
                    }

                    let Some(mut sample) = mouse.sample() else {
                        sleep_ms = WAIT_MS;
                        continue;
                    };
                    // device_query on macOS is in points; core uses physical pixels.
                    // On Windows/Linux the coords already match PhysicalPosition space —
                    // multiplying by scale_factor breaks flee/glow (esp. HiDPI Linux).
                    #[cfg(target_os = "macos")]
                    {
                        let scale = window.scale_factor().unwrap_or(1.0);
                        sample.x_phys *= scale;
                        sample.y_phys *= scale;
                    }

                    let dist = (sample.x_phys - cx).hypot(sample.y_phys - cy);
                    // Slack so we ramp up before the influence edge.
                    let near = dist <= influence_outer + 80.0;
                    let mouse_moved = match last_mouse_xy {
                        Some((x, y)) => {
                            (sample.x_phys - x).abs() > 1.0 || (sample.y_phys - y).abs() > 1.0
                        }
                        None => true,
                    };
                    last_mouse_xy = Some((sample.x_phys, sample.y_phys));

                    if !near && !mouse_moved {
                        sleep_ms = IDLE_MS;
                        continue;
                    }

                    sleep_ms = if near { ACTIVE_MS } else { IDLE_MS };

                    // Window APIs must stay outside the state lock. Holding the mutex
                    // while calling into AppKit/Win32 deadlocks when a UI command waits
                    // on the same lock (pin, settings, save).
                    // macOS layout units follow the window's backing scale: rebuild at once
                    // when an anchor jump lands the note on a screen with another scale.
                    let layout_unit = window.scale_factor().unwrap_or(1.0);
                    if cached_layout.is_none()
                        || last_layout_at.elapsed() >= Duration::from_secs(2)
                        || layout_unit != cached_layout_unit
                    {
                        if layout_unit != cached_layout_unit {
                            // Pose cached in the old units would be clamped against the new layout.
                            cached_outer = None;
                        }
                        cached_layout_unit = layout_unit;
                        cached_layout = Some(build_layout(&window));
                        last_layout_at = std::time::Instant::now();
                    }
                    let layout = cached_layout.clone().unwrap_or_default();

                    // Refresh outer bounds when near (flee/sync), after we moved the
                    // window, or periodically while idle.
                    let outer_ttl = if near {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_millis(500)
                    };
                    if cached_outer.is_none() || last_outer_at.elapsed() >= outer_ttl {
                        cached_outer = match (window.outer_position(), window.outer_size()) {
                            (Ok(pos), Ok(size)) => {
                                Some((pos.x, pos.y, size.width, size.height))
                            }
                            _ => None,
                        };
                        last_outer_at = std::time::Instant::now();
                    }
                    let outer = cached_outer;

                    let block_ttl = if near {
                        Duration::from_millis(100)
                    } else {
                        Duration::from_millis(500)
                    };
                    if last_block_at.elapsed() >= block_ttl {
                        cached_block = overlay_blocks_repulsion(&loop_handle);
                        last_block_at = std::time::Instant::now();
                    }
                    let block_repulsion = cached_block;

                    // Ctrl only matters while repulsion could run (near the note).
                    let ctrl = if near { mouse.ctrl_held() } else { false };

                    if last_debug_at.elapsed() >= Duration::from_secs(5) {
                        last_debug_at = std::time::Instant::now();
                        if let Some((x, y, w, h)) = outer {
                            debug_log(format!(
                                "mouse=({:.0},{:.0}) win=({x},{y};{w}x{h}) ctrl={ctrl} block={block_repulsion} near={near} sleep={sleep_ms}ms",
                                sample.x_phys, sample.y_phys,
                            ));
                        }
                    }

                    let (cmds, show_glow) = {
                        let mut inner = loop_state.lock();
                        inner.controller.set_layout(layout);
                        if let Some((x, y, w, h)) = outer {
                            inner.controller.sync_outer_pose(x as f64, y as f64, w as f64, h as f64);
                        }
                        inner.controller.suppress_repulsion =
                            ctrl || block_repulsion || inner.drop_hover;
                        let show_glow = inner.snapshot.prefs.show_glow;
                        (inner.controller.on_mouse(sample), show_glow)
                    };
                    apply_commands(&window, &loop_handle, &cmds, show_glow, &mut last_set_pose);
                    // If we moved the window, invalidate outer cache so the next
                    // near tick syncs the real bounds.
                    if last_set_pose.is_some()
                        && cmds.iter().any(|c| {
                            matches!(c, InteractionCommand::SetPose { .. })
                        })
                    {
                        if let Some((x, y)) = last_set_pose {
                            if let Some((_, _, w, h)) = cached_outer {
                                cached_outer = Some((x, y, w, h));
                                last_outer_at = std::time::Instant::now();
                            }
                        }
                    }
                }
            });

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building shy-notes")
        .run(|app_handle, event| {
            match event {
                RunEvent::ExitRequested { .. } | RunEvent::Exit => {
                    if let Some(state) = app_handle.try_state::<SharedState>() {
                        // App-menu "Quit" (Cmd+Q) lands here with the window still alive.
                        if matches!(event, RunEvent::ExitRequested { .. })
                            && !state.lock().main_concealed
                        {
                            capture_main_bounds(app_handle, &state);
                        }
                        let mut inner = state.lock();
                        persist_from_controller_blocking(&mut inner);
                    }
                }
                // Dock icon click while running (window may be hidden to tray).
                #[cfg(target_os = "macos")]
                RunEvent::Reopen { .. } => {
                    if let (Some(state), Some(menus)) = (
                        app_handle.try_state::<SharedState>(),
                        app_handle.try_state::<MenuHandle>(),
                    ) {
                        debug_log("macOS Dock reopen → reveal");
                        tray_reveal(app_handle, &state, &menus);
                    }
                }
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::reset_rect;

    const WORK: (f64, f64, f64, f64) = (0.0, 50.0, 2000.0, 1200.0);

    #[test]
    fn reset_keeps_size_that_fits() {
        assert_eq!(reset_rect(WORK, 1.0, (320.0, 280.0)), (80.0, 130.0, 320.0, 280.0));
    }

    #[test]
    fn reset_halves_oversized_note() {
        assert_eq!(reset_rect(WORK, 1.0, (2500.0, 400.0)), (80.0, 130.0, 1000.0, 600.0));
        assert_eq!(reset_rect(WORK, 1.0, (400.0, 1150.0)), (80.0, 130.0, 1000.0, 600.0));
    }

    #[test]
    fn reset_uses_second_monitor_origin_and_scale() {
        let work = (-1440.0, 0.0, 2880.0, 1800.0);
        assert_eq!(reset_rect(work, 2.0, (640.0, 560.0)), (-1280.0, 160.0, 640.0, 560.0));
    }

    #[test]
    fn reset_respects_min_size_on_tiny_screen() {
        let (x, y, w, h) = reset_rect((0.0, 0.0, 300.0, 200.0), 1.0, (1000.0, 1000.0));
        assert_eq!((w, h), (180.0, 120.0));
        assert_eq!((x, y), (80.0, 80.0));
    }
}
