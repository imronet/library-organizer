#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use clap::Parser;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2, ViewportCommand};
use muda::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tracing::{error, info, warn};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{fmt, EnvFilter};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use library_organizer::autostart::AutostartManager;
use library_organizer::config::{resolve_config_path, Config};
use library_organizer::courier::TransferPhase;
use library_organizer::runtime::{
    BeastConnectionStatus, DaemonController, DaemonSnapshot, DaemonStatus, DeliveryHistoryEntry,
    DeliveryOutcome, LogRingBuffer, RingBufferLayer, DEFAULT_LOG_RING_CAPACITY,
};
use library_organizer::wake::WakeServerStatus;

#[cfg(windows)]
use library_organizer::autostart::{ensure_toast_aumid_registered, WindowsHkcuRunStore};

// Mythic Signal 02 palette
const BG_CARBON: Color32 = Color32::from_rgb(0x0b, 0x0d, 0x10);
const PANEL_BG: Color32 = Color32::from_rgb(0x13, 0x17, 0x1d);
const PANEL_BG_ELEVATED: Color32 = Color32::from_rgb(0x18, 0x1e, 0x26);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(0x23, 0x2a, 0x35);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xe6, 0xed, 0xf3);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x8b, 0x94, 0x9e);
const ACCENT_CYAN: Color32 = Color32::from_rgb(0x38, 0xbd, 0xf8);
const STATUS_GREEN: Color32 = Color32::from_rgb(0x22, 0xc5, 0x5e);
const STATUS_AMBER: Color32 = Color32::from_rgb(0xf5, 0x9e, 0x0b);
const STATUS_RED: Color32 = Color32::from_rgb(0xef, 0x44, 0x44);
const STATUS_SLATE: Color32 = Color32::from_rgb(0x64, 0x74, 0x8b);

#[derive(Debug, Parser)]
#[command(
    name = "library-organizer-tray",
    version,
    about = "System tray GUI for CERBERONI library-organizer"
)]
struct TrayCli {
    /// Optional explicit path to config.toml
    #[arg(long)]
    config: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayVisualState {
    Waiting,
    Idle,
    Syncing,
    Error,
}

impl From<DaemonStatus> for TrayVisualState {
    fn from(status: DaemonStatus) -> Self {
        match status {
            DaemonStatus::WaitingForNetwork | DaemonStatus::Paused => TrayVisualState::Waiting,
            DaemonStatus::Idle => TrayVisualState::Idle,
            DaemonStatus::Syncing => TrayVisualState::Syncing,
            DaemonStatus::Error => TrayVisualState::Error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelTab {
    Overview,
    Logs,
    Settings,
}

#[derive(Debug)]
enum UiAction {
    OpenPanel,
    SyncNow,
    TogglePause,
    OpenOrganizedDir,
    OpenConfigFile,
    ToggleAutostart,
    Quit,
}

#[cfg(windows)]
mod win_platform {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::Path;
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use tauri_winrt_notification::{Duration as ToastDuration, Toast};
    use tracing::warn;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
        INFINITE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

    use library_organizer::autostart::TOAST_AUMID;
    use library_organizer::runtime::NotificationEvent;

    const MUTEX_NAME: &str = r"Local\CERBERONI_LibraryOrganizerTray_SingleInstance_v1";
    const SHOW_EVENT_NAME: &str = r"Local\CERBERONI_LibraryOrganizerTray_ShowPanel_v1";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    pub struct SingleInstanceGuard {
        mutex_handle: HANDLE,
        event_handle: HANDLE,
        stopping: Arc<AtomicBool>,
        listener: Option<JoinHandle<()>>,
    }

    // SAFETY: Windows kernel mutex/event handles are process-wide and safe to close from any thread.
    unsafe impl Send for SingleInstanceGuard {}

    impl SingleInstanceGuard {
        /// Acquires the single-instance Windows named mutex.
        /// Returns `Ok(Some(guard))` if this is the primary instance, or `Ok(None)` if another
        /// instance is already running (after signaling it to bring its panel to the foreground).
        pub fn acquire() -> Result<Option<Self>, String> {
            let mutex_wide = to_wide_null(MUTEX_NAME);
            let mutex_handle = unsafe { CreateMutexW(ptr::null(), 0, mutex_wide.as_ptr()) };
            if mutex_handle.is_null() {
                return Err(format!(
                    "failed to create single-instance mutex (os error {})",
                    unsafe { GetLastError() }
                ));
            }

            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                signal_existing_instance();
                unsafe {
                    CloseHandle(mutex_handle);
                }
                return Ok(None);
            }

            let event_wide = to_wide_null(SHOW_EVENT_NAME);
            let event_handle = unsafe { CreateEventW(ptr::null(), 0, 0, event_wide.as_ptr()) };
            if event_handle.is_null() {
                let err = unsafe { GetLastError() };
                unsafe {
                    CloseHandle(mutex_handle);
                }
                return Err(format!(
                    "failed to create single-instance wake event (os error {err})"
                ));
            }

            Ok(Some(Self {
                mutex_handle,
                event_handle,
                stopping: Arc::new(AtomicBool::new(false)),
                listener: None,
            }))
        }

        pub fn start_show_listener<F>(&mut self, on_show: F)
        where
            F: Fn() + Send + 'static,
        {
            let raw_event = self.event_handle as usize;
            let stopping = Arc::clone(&self.stopping);
            if let Ok(handle) = thread::Builder::new()
                .name("single-instance-listener".to_string())
                .spawn(move || {
                    let event_handle = raw_event as HANDLE;
                    loop {
                        let res = unsafe { WaitForSingleObject(event_handle, INFINITE) };
                        if stopping.load(Ordering::Acquire) {
                            break;
                        }
                        if res == WAIT_OBJECT_0 {
                            on_show();
                        } else {
                            break;
                        }
                    }
                })
            {
                self.listener = Some(handle);
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            unsafe {
                SetEvent(self.event_handle);
            }
            if let Some(handle) = self.listener.take() {
                let _ = handle.join();
            }
            unsafe {
                CloseHandle(self.event_handle);
                CloseHandle(self.mutex_handle);
            }
        }
    }

    fn signal_existing_instance() {
        let event_wide = to_wide_null(SHOW_EVENT_NAME);
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event_wide.as_ptr()) };
        if !handle.is_null() {
            unsafe {
                SetEvent(handle);
                CloseHandle(handle);
            }
        }
    }

    pub fn show_startup_error_dialog(title: &str, message: &str) {
        let title_w = to_wide_null(title);
        let msg_w = to_wide_null(message);
        unsafe {
            MessageBoxW(
                ptr::null_mut(),
                msg_w.as_ptr(),
                title_w.as_ptr(),
                MB_OK | MB_ICONERROR,
            );
        }
    }

    pub fn open_directory_in_explorer(dir: &Path) -> Result<(), String> {
        let target = if dir.exists() {
            dir.to_path_buf()
        } else {
            return Err(format!("la carpeta '{}' no existe aun", dir.display()));
        };
        Command::new("explorer.exe")
            .arg(&target)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("no se pudo abrir Explorer en '{}': {e}", target.display()))
    }

    pub fn open_file_with_default_app(file: &Path) -> Result<(), String> {
        let file_str = file
            .to_str()
            .ok_or_else(|| "ruta de archivo no es UTF-8 valido".to_string())?;
        Command::new("cmd")
            .args(["/C", "start", "", file_str])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(|e| format!("no se pudo abrir '{}': {e}", file.display()))
    }

    pub fn send_windows_toast(event: NotificationEvent) {
        thread::spawn(move || {
            let (title, line1, line2) = match event {
                NotificationEvent::DeliveryCompleted {
                    title,
                    organized_count,
                    untagged_count,
                    ..
                } => {
                    let detail = if untagged_count > 0 {
                        format!(
                            "Lista en tu biblioteca ({organized_count} organizados, {untagged_count} sin tags)."
                        )
                    } else {
                        "Verificada (SHA-256) y lista en tu biblioteca organizada.".to_string()
                    };
                    ("Entrega organizada".to_string(), title, detail)
                }
                NotificationEvent::PersistentError { title, message } => {
                    let short_msg: String = message.chars().take(160).collect();
                    (
                        title,
                        short_msg,
                        "Abre el panel de CERBERONI para revisar los logs.".to_string(),
                    )
                }
            };

            let primary = Toast::new(TOAST_AUMID)
                .title(&title)
                .text1(&line1)
                .text2(&line2)
                .duration(ToastDuration::Short)
                .show();

            if let Err(err_aumid) = primary {
                let fallback = Toast::new(Toast::POWERSHELL_APP_ID)
                    .title(&title)
                    .text1(&line1)
                    .text2(&line2)
                    .duration(ToastDuration::Short)
                    .show();
                if let Err(err_ps) = fallback {
                    warn!(
                        aumid_error = %err_aumid,
                        fallback_error = %err_ps,
                        "failed to display Windows Toast notification"
                    );
                }
            }
        });
    }
}

#[cfg(not(windows))]
mod win_platform {
    use std::path::Path;
    use library_organizer::runtime::NotificationEvent;

    pub struct SingleInstanceGuard;
    impl SingleInstanceGuard {
        pub fn acquire() -> Result<Option<Self>, String> {
            Ok(Some(Self))
        }
        pub fn start_show_listener<F>(&mut self, _on_show: F)
        where
            F: Fn() + Send + 'static,
        {
        }
    }
    pub fn show_startup_error_dialog(_title: &str, message: &str) {
        eprintln!("{message}");
    }
    pub fn open_directory_in_explorer(_dir: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn open_file_with_default_app(_file: &Path) -> Result<(), String> {
        Ok(())
    }
    pub fn send_windows_toast(_event: NotificationEvent) {}
}

/// Generates a crisp 32x32 RGBA Mythic Signal 02 emblem icon without external `.ico` files.
fn generate_tray_rgba(state: TrayVisualState) -> Vec<u8> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];

    let accent: [u8; 3] = match state {
        TrayVisualState::Waiting => [0xf5, 0x9e, 0x0b], // Amber
        TrayVisualState::Idle => [0x22, 0xc5, 0x5e],    // Green
        TrayVisualState::Syncing => [0x38, 0xbd, 0xf8], // Cyan
        TrayVisualState::Error => [0xef, 0x44, 0x44],   // Red
    };
    let ring_secondary: [u8; 3] = match state {
        TrayVisualState::Waiting => [0x64, 0x74, 0x8b], // Slate-gray outer tint for waiting
        _ => accent,
    };

    let bg: [u8; 3] = [0x0b, 0x0d, 0x10];
    let disc: [u8; 3] = [0x1b, 0x22, 0x2c];
    let light: [u8; 3] = [0xe6, 0xed, 0xf3];

    let center = (SIZE as f32 - 1.0) * 0.5;
    let outer_r = 15.0_f32;
    let ring_inner_r = 11.4_f32;
    let groove_outer_r = 8.4_f32;
    let groove_inner_r = 6.9_f32;
    let core_r = 4.2_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();

            // Anti-aliased outer circular alpha
            let alpha = if dist <= outer_r - 0.8 {
                255u8
            } else if dist >= outer_r + 0.8 {
                0u8
            } else {
                let t = 1.0 - (dist - (outer_r - 0.8)) / 1.6;
                (t.clamp(0.0, 1.0) * 255.0) as u8
            };

            let rgb = if dist >= ring_inner_r {
                // For Waiting state, split outer ring between slate gray and amber for clear visual cue
                if state == TrayVisualState::Waiting && dx < 0.0 {
                    ring_secondary
                } else {
                    accent
                }
            } else if dist >= groove_inner_r && dist <= groove_outer_r {
                light
            } else if dist <= core_r {
                accent
            } else if dist <= ring_inner_r - 1.2 {
                disc
            } else {
                bg
            };

            let idx = (y * SIZE + x) * 4;
            rgba[idx] = rgb[0];
            rgba[idx + 1] = rgb[1];
            rgba[idx + 2] = rgb[2];
            rgba[idx + 3] = alpha;
        }
    }

    rgba
}

fn build_tray_icon(state: TrayVisualState) -> Result<Icon, String> {
    let rgba = generate_tray_rgba(state);
    Icon::from_rgba(rgba, 32, 32).map_err(|e| format!("failed to build tray icon: {e}"))
}

fn build_window_icon() -> egui::IconData {
    egui::IconData {
        rgba: generate_tray_rgba(TrayVisualState::Syncing),
        width: 32,
        height: 32,
    }
}

struct TrayMenuHandles {
    _tray: TrayIcon,
    status_item: MenuItem,
    pause_item: MenuItem,
    autostart_item: CheckMenuItem,
    open_id: MenuId,
    sync_id: MenuId,
    pause_id: MenuId,
    organized_id: MenuId,
    config_id: MenuId,
    autostart_id: MenuId,
    quit_id: MenuId,
}

impl TrayMenuHandles {
    fn create(
        initial_status: DaemonStatus,
        initial_paused: bool,
        initial_autostart: bool,
        initial_tooltip: &str,
    ) -> Result<Self, String> {
        let status_item = MenuItem::new(format!("Estado: {}", initial_status.label_es()), false, None);
        let open_item = MenuItem::new("Abrir panel", true, None);
        let sync_item = MenuItem::new("Sincronizar ahora", true, None);
        let pause_label = if initial_paused {
            "Reanudar sincronizacion automatica"
        } else {
            "Pausar sincronizacion automatica"
        };
        let pause_item = MenuItem::new(pause_label, true, None);
        let organized_item = MenuItem::new("Abrir carpeta Organizada", true, None);
        let config_item = MenuItem::new("Abrir config.toml", true, None);
        let autostart_item = CheckMenuItem::new("Iniciar con Windows", true, initial_autostart, None);
        let quit_item = MenuItem::new("Salir", true, None);

        let open_id = open_item.id().clone();
        let sync_id = sync_item.id().clone();
        let pause_id = pause_item.id().clone();
        let organized_id = organized_item.id().clone();
        let config_id = config_item.id().clone();
        let autostart_id = autostart_item.id().clone();
        let quit_id = quit_item.id().clone();

        let menu = Menu::new();
        menu.append(&status_item)
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&open_item))
            .and_then(|_| menu.append(&sync_item))
            .and_then(|_| menu.append(&pause_item))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&organized_item))
            .and_then(|_| menu.append(&config_item))
            .and_then(|_| menu.append(&autostart_item))
            .and_then(|_| menu.append(&PredefinedMenuItem::separator()))
            .and_then(|_| menu.append(&quit_item))
            .map_err(|e| format!("failed to construct tray context menu: {e}"))?;

        let icon = build_tray_icon(TrayVisualState::from(initial_status))?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(initial_tooltip)
            .with_icon(icon)
            .build()
            .map_err(|e| format!("failed to build system tray icon: {e}"))?;

        Ok(Self {
            _tray: tray,
            status_item,
            pause_item,
            autostart_item,
            open_id,
            sync_id,
            pause_id,
            organized_id,
            config_id,
            autostart_id,
            quit_id,
        })
    }

    fn update_icon(&self, visual: TrayVisualState) {
        if let Ok(icon) = build_tray_icon(visual) {
            let _ = self._tray.set_icon(Some(icon));
        }
    }

    fn update_tooltip(&self, tooltip: &str) {
        let _ = self._tray.set_tooltip(Some(tooltip));
    }

    fn update_status_text(&self, status: DaemonStatus) {
        self.status_item
            .set_text(format!("Estado: {}", status.label_es()));
    }

    fn update_pause_text(&self, paused: bool) {
        let label = if paused {
            "Reanudar sincronizacion automatica"
        } else {
            "Pausar sincronizacion automatica"
        };
        self.pause_item.set_text(label);
    }

    fn update_autostart_checked(&self, enabled: bool) {
        self.autostart_item.set_checked(enabled);
    }
}

fn format_tooltip(snap: &DaemonSnapshot) -> String {
    let last_sync = snap.last_sync_time.as_deref().unwrap_or("Pendiente");
    format!(
        "CERBERONI Library Organizer\nEstado: {}\nUltima sync: {}",
        snap.status.label_es(),
        last_sync
    )
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn apply_mythic_signal_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.dark_mode = true;
    visuals.panel_fill = BG_CARBON;
    visuals.window_fill = BG_CARBON;
    visuals.extreme_bg_color = Color32::from_rgb(0x08, 0x0a, 0x0d);
    visuals.faint_bg_color = PANEL_BG;
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0x38, 0xbd, 0xf8, 0x44);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);

    visuals.widgets.noninteractive.bg_fill = PANEL_BG;
    visuals.widgets.noninteractive.weak_bg_fill = PANEL_BG;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    visuals.widgets.inactive.bg_fill = PANEL_BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = PANEL_BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x1e, 0x26, 0x31);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x1e, 0x26, 0x31);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(6);

    visuals.widgets.active.bg_fill = Color32::from_rgb(0x23, 0x30, 0x40);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(0x23, 0x30, 0x40);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.active.corner_radius = CornerRadius::same(6);

    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    ctx.set_style_of(egui::Theme::Dark, style);
}

struct TrayGuiApp {
    controller: Arc<DaemonController>,
    log_ring: Arc<LogRingBuffer>,
    tray: TrayMenuHandles,
    action_rx: mpsc::Receiver<UiAction>,
    explicit_config: Option<PathBuf>,
    active_tab: PanelTab,
    autostart_enabled: bool,
    auto_scroll_logs: bool,
    quit_requested: Arc<AtomicBool>,
    last_visual_state: TrayVisualState,
    last_daemon_status: DaemonStatus,
    last_paused: bool,
    last_tooltip: String,
    feedback_banner: Option<(String, bool, Instant)>,
    _single_instance: Option<win_platform::SingleInstanceGuard>,
}

impl TrayGuiApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        controller: Arc<DaemonController>,
        log_ring: Arc<LogRingBuffer>,
        explicit_config: Option<PathBuf>,
        mut single_instance: Option<win_platform::SingleInstanceGuard>,
        repaint_hook_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    ) -> Result<Self, String> {
        apply_mythic_signal_style(&cc.egui_ctx);

        let snap = controller.snapshot();
        let autostart_enabled = read_autostart_enabled();
        let initial_tooltip = format_tooltip(&snap);

        let tray = TrayMenuHandles::create(
            snap.status,
            snap.paused,
            autostart_enabled,
            &initial_tooltip,
        )?;

        let (action_tx, action_rx) = mpsc::channel::<UiAction>();

        // Wire daemon + log repaint callback
        let egui_ctx_repaint = cc.egui_ctx.clone();
        let repaint_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            egui_ctx_repaint.request_repaint();
        });
        *repaint_hook_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&repaint_fn));
        controller.set_callbacks(
            Some(Arc::clone(&repaint_fn)),
            Some(Arc::new(win_platform::send_windows_toast)),
        );

        // Wire single-instance show-panel listener
        if let Some(guard) = single_instance.as_mut() {
            let tx = action_tx.clone();
            let ctx = cc.egui_ctx.clone();
            guard.start_show_listener(move || {
                let _ = tx.send(UiAction::OpenPanel);
                ctx.request_repaint();
            });
        }

        // Wire tray icon clicks (left-click or double-click opens panel)
        {
            let tx = action_tx.clone();
            let ctx = cc.egui_ctx.clone();
            TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
                let should_open = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } | TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    }
                );
                if should_open {
                    let _ = tx.send(UiAction::OpenPanel);
                    ctx.request_repaint();
                }
            }));
        }

        // Wire tray context menu events
        {
            let tx = action_tx.clone();
            let ctx = cc.egui_ctx.clone();
            let open_id = tray.open_id.clone();
            let sync_id = tray.sync_id.clone();
            let pause_id = tray.pause_id.clone();
            let organized_id = tray.organized_id.clone();
            let config_id = tray.config_id.clone();
            let autostart_id = tray.autostart_id.clone();
            let quit_id = tray.quit_id.clone();

            MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
                let action = if event.id == open_id {
                    Some(UiAction::OpenPanel)
                } else if event.id == sync_id {
                    Some(UiAction::SyncNow)
                } else if event.id == pause_id {
                    Some(UiAction::TogglePause)
                } else if event.id == organized_id {
                    Some(UiAction::OpenOrganizedDir)
                } else if event.id == config_id {
                    Some(UiAction::OpenConfigFile)
                } else if event.id == autostart_id {
                    Some(UiAction::ToggleAutostart)
                } else if event.id == quit_id {
                    Some(UiAction::Quit)
                } else {
                    None
                };

                if let Some(act) = action {
                    let _ = tx.send(act);
                    ctx.request_repaint();
                }
            })));
        }

        Ok(Self {
            controller,
            log_ring,
            tray,
            action_rx,
            explicit_config,
            active_tab: PanelTab::Overview,
            autostart_enabled,
            auto_scroll_logs: true,
            quit_requested: Arc::new(AtomicBool::new(false)),
            last_visual_state: TrayVisualState::from(snap.status),
            last_daemon_status: snap.status,
            last_paused: snap.paused,
            last_tooltip: initial_tooltip,
            feedback_banner: None,
            _single_instance: single_instance,
        })
    }

    fn set_feedback(&mut self, msg: impl Into<String>, is_error: bool) {
        self.feedback_banner = Some((msg.into(), is_error, Instant::now()));
    }

    fn apply_autostart(&mut self, desired: bool) {
        match set_autostart_enabled(desired, self.explicit_config.as_deref()) {
            Ok(()) => {
                self.autostart_enabled = desired;
                self.tray.update_autostart_checked(desired);
                let msg = if desired {
                    "Inicio automatico con Windows habilitado (HKCU\\...\\Run)."
                } else {
                    "Inicio automatico con Windows deshabilitado."
                };
                info!("{msg}");
                self.set_feedback(msg, false);
            }
            Err(err) => {
                error!(error = %err, "failed to update Windows autostart registry entry");
                self.tray.update_autostart_checked(self.autostart_enabled);
                self.set_feedback(format!("Error al actualizar inicio automatico: {err}"), true);
            }
        }
    }

    fn process_pending_actions(&mut self, ctx: &egui::Context) {
        while let Ok(action) = self.action_rx.try_recv() {
            match action {
                UiAction::OpenPanel => {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                UiAction::SyncNow => {
                    self.controller.sync_now();
                    self.set_feedback("Sincronizacion inmediata solicitada.", false);
                }
                UiAction::TogglePause => {
                    let paused = self.controller.toggle_paused();
                    self.tray.update_pause_text(paused);
                    self.last_paused = paused;
                }
                UiAction::OpenOrganizedDir => {
                    let dir = self.controller.current_config().organized_dir;
                    if let Err(err) = win_platform::open_directory_in_explorer(&dir) {
                        warn!(error = %err, "failed to open organized_dir");
                        self.set_feedback(err, true);
                    }
                }
                UiAction::OpenConfigFile => {
                    let path = self.controller.config_path().clone();
                    if let Err(err) = win_platform::open_file_with_default_app(&path) {
                        warn!(error = %err, "failed to open config.toml");
                        self.set_feedback(err, true);
                    }
                }
                UiAction::ToggleAutostart => {
                    let desired = !self.autostart_enabled;
                    self.apply_autostart(desired);
                }
                UiAction::Quit => {
                    self.quit_requested.store(true, Ordering::Release);
                    self.controller.shutdown();
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }

    fn sync_tray_visuals(&mut self, snap: &DaemonSnapshot) {
        let visual = TrayVisualState::from(snap.status);
        if visual != self.last_visual_state {
            self.tray.update_icon(visual);
            self.last_visual_state = visual;
        }
        if snap.status != self.last_daemon_status {
            self.tray.update_status_text(snap.status);
            self.last_daemon_status = snap.status;
        }
        if snap.paused != self.last_paused {
            self.tray.update_pause_text(snap.paused);
            self.last_paused = snap.paused;
        }
        let tooltip = format_tooltip(snap);
        if tooltip != self.last_tooltip {
            self.tray.update_tooltip(&tooltip);
            self.last_tooltip = tooltip;
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui, snap: &DaemonSnapshot) {
        egui::Frame::new()
            .fill(PANEL_BG)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("CERBERONI | LIBRARY ORGANIZER")
                                .size(14.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(3.0);
                        ui.horizontal_wrapped(|ui| {
                            let (beast_color, beast_text) = match &snap.beast_status {
                                BeastConnectionStatus::Connected => {
                                    (STATUS_GREEN, "The Beast: Conectado")
                                }
                                BeastConnectionStatus::Unknown => {
                                    (STATUS_SLATE, "The Beast: Verificando")
                                }
                                BeastConnectionStatus::Unreachable(_) => {
                                    (STATUS_AMBER, "The Beast: Sin conexion")
                                }
                                BeastConnectionStatus::AuthRejected(_) => {
                                    (STATUS_RED, "The Beast: Token 401")
                                }
                            };
                            status_badge(ui, beast_color, beast_text);

                            let (wake_color, wake_text) = match &snap.wake_status {
                                WakeServerStatus::Listening(addr) => {
                                    (STATUS_GREEN, format!("Wake: {addr}"))
                                }
                                WakeServerStatus::WaitingForNetwork { target, attempts, .. } => (
                                    STATUS_AMBER,
                                    format!("Wake: Esperando Tailscale ({target}, intento {attempts})"),
                                ),
                                WakeServerStatus::Starting => {
                                    (STATUS_SLATE, "Wake: Iniciando".to_string())
                                }
                                WakeServerStatus::Error(_) => {
                                    (STATUS_RED, "Wake: Error de bind".to_string())
                                }
                                WakeServerStatus::Stopped => {
                                    (STATUS_SLATE, "Wake: Detenido".to_string())
                                }
                            };
                            status_badge(ui, wake_color, &wake_text);
                        });
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let pause_text = if snap.paused { "Reanudar" } else { "Pausar" };
                        if ui.button(pause_text).clicked() {
                            let next = self.controller.toggle_paused();
                            self.tray.update_pause_text(next);
                            self.last_paused = next;
                        }

                        let sync_btn = egui::Button::new(
                            RichText::new("Sincronizar ahora")
                                .color(BG_CARBON)
                                .strong(),
                        )
                        .fill(ACCENT_CYAN);
                        if ui.add_enabled(!snap.syncing, sync_btn).clicked() {
                            self.controller.sync_now();
                        }
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    tab_button(ui, &mut self.active_tab, PanelTab::Overview, "Resumen");
                    tab_button(
                        ui,
                        &mut self.active_tab,
                        PanelTab::Logs,
                        &format!("Logs ({})", self.log_ring.len()),
                    );
                    tab_button(ui, &mut self.active_tab, PanelTab::Settings, "Ajustes");

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let last = snap.last_sync_time.as_deref().unwrap_or("Pendiente");
                        ui.label(
                            RichText::new(format!("Ultima sync: {last}"))
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    });
                });
            });
    }

    fn render_feedback_banner(&mut self, ui: &mut egui::Ui) {
        let expired = self
            .feedback_banner
            .as_ref()
            .map(|(_, _, ts)| ts.elapsed().as_secs() >= 6)
            .unwrap_or(false);
        if expired {
            self.feedback_banner = None;
        }

        if let Some((msg, is_error, _)) = &self.feedback_banner {
            let stroke_color = if *is_error { STATUS_RED } else { ACCENT_CYAN };
            egui::Frame::new()
                .fill(PANEL_BG_ELEVATED)
                .stroke(Stroke::new(1.0, stroke_color))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.label(RichText::new(msg).size(12.0).color(TEXT_PRIMARY));
                });
        }
    }

    fn render_overview_tab(&mut self, ui: &mut egui::Ui, snap: &DaemonSnapshot) {
        // Activity / progress card
        egui::Frame::new()
            .fill(PANEL_BG)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let dot_color = match snap.status {
                        DaemonStatus::Idle => STATUS_GREEN,
                        DaemonStatus::Syncing => ACCENT_CYAN,
                        DaemonStatus::WaitingForNetwork | DaemonStatus::Paused => STATUS_AMBER,
                        DaemonStatus::Error => STATUS_RED,
                    };
                    paint_dot(ui, dot_color, 4.5);
                    ui.label(
                        RichText::new(format!("Actividad: {}", snap.status.label_es()))
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                });

                ui.add_space(6.0);

                if let Some(progress) = &snap.active_transfer {
                    let phase_text = match progress.phase {
                        TransferPhase::DownloadingAndVerifying => "Descargando y verificando SHA-256",
                        TransferPhase::Organizing => "Organizando pistas y extras en disco",
                        TransferPhase::Acknowledging => "Enviando confirmacion ACK a The Beast",
                    };
                    ui.label(
                        RichText::new(format!(
                            "Entrega {} - {}",
                            short_id(&progress.job_id),
                            phase_text
                        ))
                        .size(12.0)
                        .color(ACCENT_CYAN),
                    );
                    if !progress.current_file.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "Archivo {}/{}: {}",
                                progress.file_index, progress.total_files, progress.current_file
                            ))
                            .size(11.5)
                            .color(TEXT_MUTED),
                        );
                    }
                    let frac = if progress.bytes_total > 0 {
                        (progress.bytes_done as f32 / progress.bytes_total as f32).clamp(0.0, 1.0)
                    } else if progress.total_files > 0 {
                        (progress.file_index as f32 / progress.total_files as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .fill(ACCENT_CYAN)
                            .text(format!(
                                "{} / {} ({:.0}%)",
                                format_bytes(progress.bytes_done),
                                format_bytes(progress.bytes_total),
                                frac * 100.0
                            )),
                    );
                } else if snap.syncing {
                    ui.label(
                        RichText::new("Consultando /handoff/pending en The Courier...")
                            .size(12.0)
                            .color(ACCENT_CYAN),
                    );
                } else if let Some(err) = &snap.last_error {
                    ui.label(
                        RichText::new(format!("Ultimo error: {err}"))
                            .size(12.0)
                            .color(STATUS_RED),
                    );
                } else if let WakeServerStatus::WaitingForNetwork { target, .. } = &snap.wake_status
                {
                    ui.label(
                        RichText::new(format!(
                            "Esperando a que la interfaz Tailscale ({target}) este disponible. Reintentando cada 5s sin fallback a 0.0.0.0."
                        ))
                        .size(12.0)
                        .color(STATUS_AMBER),
                    );
                } else if snap.paused {
                    ui.label(
                        RichText::new(
                            "Sincronizacion automatica en pausa. Usa 'Sincronizar ahora' o 'Reanudar' cuando desees continuar.",
                        )
                        .size(12.0)
                        .color(TEXT_MUTED),
                    );
                } else {
                    ui.label(
                        RichText::new(
                            "En reposo (0% CPU). Esperando notificacion instantanea /wake o proximo ciclo programado.",
                        )
                        .size(12.0)
                        .color(TEXT_MUTED),
                    );
                }
            });

        ui.add_space(8.0);

        // Recent deliveries card
        egui::Frame::new()
            .fill(PANEL_BG)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Historial reciente de entregas")
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Abrir carpeta Organizada").clicked() {
                            let dir = self.controller.current_config().organized_dir;
                            if let Err(err) = win_platform::open_directory_in_explorer(&dir) {
                                self.set_feedback(err, true);
                            }
                        }
                    });
                });

                ui.add_space(6.0);

                if snap.history.is_empty() {
                    ui.label(
                        RichText::new("Aun no hay entregas registradas en el historial.")
                            .size(12.0)
                            .color(TEXT_MUTED),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("history_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for entry in &snap.history {
                                self.render_history_row(ui, entry);
                                ui.add_space(4.0);
                            }
                        });
                }
            });
    }

    fn render_history_row(&mut self, ui: &mut egui::Ui, entry: &DeliveryHistoryEntry) {
        egui::Frame::new()
            .fill(PANEL_BG_ELEVATED)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (badge_color, badge_label) = match entry.outcome {
                        DeliveryOutcome::Ok => (STATUS_GREEN, "OK"),
                        DeliveryOutcome::ReAcked => (ACCENT_CYAN, "RE-ACK"),
                        DeliveryOutcome::Error => (STATUS_RED, "ERROR"),
                    };
                    status_badge(ui, badge_color, badge_label);

                    ui.label(
                        RichText::new(entry.short_job_id())
                            .monospace()
                            .size(11.5)
                            .color(TEXT_MUTED),
                    )
                    .on_hover_text(&entry.job_id);

                    ui.label(
                        RichText::new(&entry.title)
                            .size(12.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Abrir carpeta").clicked() {
                            let target = if entry.destination_dir.exists() {
                                entry.destination_dir.clone()
                            } else {
                                self.controller.current_config().organized_dir
                            };
                            if let Err(err) = win_platform::open_directory_in_explorer(&target) {
                                self.set_feedback(err, true);
                            }
                        }
                        ui.label(
                            RichText::new(&entry.timestamp)
                                .size(11.0)
                                .color(TEXT_MUTED),
                        );
                    });
                });

                if let Some(err) = &entry.error {
                    ui.add_space(2.0);
                    ui.label(RichText::new(err).size(11.0).color(STATUS_RED));
                }
            });
    }

    fn render_logs_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::Frame::new()
            .fill(PANEL_BG)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                let entries = self.log_ring.snapshot();
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Logs en vivo ({} / {} lineas)",
                            entries.len(),
                            self.log_ring.capacity()
                        ))
                        .size(13.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Copiar logs").clicked() {
                            let text = self.log_ring.format_plain_text();
                            ctx.copy_text(text);
                            self.set_feedback("Logs copiados al portapapeles.", false);
                        }
                        ui.checkbox(&mut self.auto_scroll_logs, "Auto-scroll");
                    });
                });

                ui.add_space(6.0);

                egui::Frame::new()
                    .fill(BG_CARBON)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("live_logs_scroll")
                            .stick_to_bottom(self.auto_scroll_logs)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                if entries.is_empty() {
                                    ui.label(
                                        RichText::new("Sin eventos de log registrados todavia.")
                                            .monospace()
                                            .size(11.5)
                                            .color(TEXT_MUTED),
                                    );
                                } else {
                                    for entry in &entries {
                                        let color = match entry.level.as_str() {
                                            "ERROR" => STATUS_RED,
                                            "WARN" => STATUS_AMBER,
                                            "DEBUG" | "TRACE" => TEXT_MUTED,
                                            _ => TEXT_PRIMARY,
                                        };
                                        ui.label(
                                            RichText::new(entry.format_line())
                                                .monospace()
                                                .size(11.0)
                                                .color(color),
                                        );
                                    }
                                }
                            });
                    });
            });
    }

    fn render_settings_tab(&mut self, ui: &mut egui::Ui) {
        let cfg = self.controller.current_config();
        let cfg_path = self.controller.config_path().clone();

        egui::Frame::new()
            .fill(PANEL_BG)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Ajustes y rutas activas")
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Recargar config.toml").clicked() {
                            match self.controller.reload_config() {
                                Ok(()) => {
                                    self.set_feedback("config.toml recargado correctamente.", false);
                                }
                                Err(err) => {
                                    error!(error = %err, "failed to reload config.toml");
                                    self.set_feedback(format!("Error al recargar config.toml: {err}"), true);
                                }
                            }
                        }
                        if ui.button("Abrir config.toml").clicked() {
                            if let Err(err) = win_platform::open_file_with_default_app(&cfg_path) {
                                self.set_feedback(err, true);
                            }
                        }
                    });
                });

                ui.add_space(8.0);

                let mut autostart = self.autostart_enabled;
                if ui
                    .checkbox(
                        &mut autostart,
                        "Iniciar con Windows (HKCU\\...\\Run, sin permisos de administrador)",
                    )
                    .changed()
                {
                    self.apply_autostart(autostart);
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Grid::new("settings_grid")
                            .num_columns(2)
                            .spacing([14.0, 6.0])
                            .striped(true)
                            .show(ui, |ui| {
                                setting_row(ui, "Archivo config.toml", &cfg_path.display().to_string());
                                setting_row(ui, "beast_base_url", &cfg.beast_base_url);
                                setting_row(ui, "wake_bind_addr", &cfg.wake_bind_addr);
                                setting_row(ui, "lan_token", "Configurado (oculto)");
                                setting_row(
                                    ui,
                                    "poll_interval_secs",
                                    &format!("{} s", cfg.poll_interval_secs),
                                );
                                setting_row(
                                    ui,
                                    "http_timeout_secs",
                                    &format!("{} s", cfg.http_timeout_secs),
                                );
                                setting_row(
                                    ui,
                                    "Notificaciones Toast",
                                    if cfg.notifications_enabled {
                                        "Habilitadas"
                                    } else {
                                        "Silenciadas"
                                    },
                                );
                                setting_row(
                                    ui,
                                    "staging_dir",
                                    &cfg.staging_dir.display().to_string(),
                                );
                                setting_row(
                                    ui,
                                    "organized_dir",
                                    &cfg.organized_dir.display().to_string(),
                                );
                                setting_row(
                                    ui,
                                    "untagged_dir",
                                    &cfg.untagged_dir.display().to_string(),
                                );
                                setting_row(
                                    ui,
                                    "state_db_path",
                                    &cfg.state_db_path.display().to_string(),
                                );
                                setting_row(
                                    ui,
                                    "Directorio de logs",
                                    &cfg.effective_log_dir().display().to_string(),
                                );
                            });
                    });
            });
    }
}

impl eframe::App for TrayGuiApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.process_pending_actions(ctx);

        let snap = self.controller.snapshot();
        self.sync_tray_visuals(&snap);

        // Intercept window X button: hide back to system tray without killing the daemon.
        if ctx.input(|i| i.viewport().close_requested())
            && !self.quit_requested.load(Ordering::Acquire)
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.controller.snapshot();

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_CARBON)
                    .inner_margin(Margin::same(12)),
            )
            .show(ui, |ui| {
                self.render_header(ui, &snap);
                ui.add_space(8.0);
                self.render_feedback_banner(ui);
                if self.feedback_banner.is_some() {
                    ui.add_space(6.0);
                }

                match self.active_tab {
                    PanelTab::Overview => self.render_overview_tab(ui, &snap),
                    PanelTab::Logs => self.render_logs_tab(ui, &ctx),
                    PanelTab::Settings => self.render_settings_tab(ui),
                }
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.controller.shutdown();
    }
}

fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_string()
    } else {
        format!("{}...", &id[..12])
    }
}

fn paint_dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(radius * 2.0 + 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

fn status_badge(ui: &mut egui::Ui, color: Color32, text: &str) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28);
    let stroke = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120);
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                paint_dot(ui, color, 3.0);
                ui.label(RichText::new(text).size(11.0).color(TEXT_PRIMARY));
            });
        });
}

fn tab_button(ui: &mut egui::Ui, active: &mut PanelTab, tab: PanelTab, label: &str) {
    let selected = *active == tab;
    let fill = if selected {
        Color32::from_rgba_unmultiplied(0x38, 0xbd, 0xf8, 0x2a)
    } else {
        PANEL_BG_ELEVATED
    };
    let stroke = if selected { ACCENT_CYAN } else { BORDER_SUBTLE };
    let text_color = if selected { ACCENT_CYAN } else { TEXT_PRIMARY };
    let btn = egui::Button::new(RichText::new(label).size(12.0).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke));
    if ui.add(btn).clicked() {
        *active = tab;
    }
}

fn setting_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(RichText::new(label).size(12.0).color(TEXT_MUTED));
    ui.label(
        RichText::new(value)
            .monospace()
            .size(11.5)
            .color(TEXT_PRIMARY),
    );
    ui.end_row();
}

#[cfg(windows)]
fn read_autostart_enabled() -> bool {
    let mgr = AutostartManager::new(WindowsHkcuRunStore);
    mgr.is_enabled().unwrap_or(false)
}

#[cfg(not(windows))]
fn read_autostart_enabled() -> bool {
    false
}

#[cfg(windows)]
fn set_autostart_enabled(enabled: bool, config_override: Option<&Path>) -> Result<(), String> {
    let exe_path =
        std::env::current_exe().map_err(|e| format!("failed to resolve current exe path: {e}"))?;
    let mgr = AutostartManager::new(WindowsHkcuRunStore);
    mgr.set_enabled(enabled, &exe_path, config_override)
}

#[cfg(not(windows))]
fn set_autostart_enabled(_enabled: bool, _config_override: Option<&Path>) -> Result<(), String> {
    Ok(())
}

fn init_tray_logging(
    log_dir: &Path,
    log_ring: Arc<LogRingBuffer>,
    repaint_hook_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
) -> Option<WorkerGuard> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let on_log: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if let Some(cb) = repaint_hook_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            cb();
        }
    });
    let ring_layer = RingBufferLayer::new(log_ring, Some(on_log));

    if fs::create_dir_all(log_dir).is_ok() {
        let file_appender = tracing_appender::rolling::daily(log_dir, "library-organizer.log");
        let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
        let file_layer = fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_writer(non_blocking);

        let _ = tracing_subscriber::registry()
            .with(env_filter)
            .with(file_layer)
            .with(ring_layer)
            .try_init();
        return Some(guard);
    }

    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(ring_layer)
        .try_init();
    None
}

fn main() -> ExitCode {
    let cli = TrayCli::parse();

    // 1. Single-instance guard (prevents two instances competing for wake_bind_addr port 8788).
    let single_instance = match win_platform::SingleInstanceGuard::acquire() {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            win_platform::show_startup_error_dialog("CERBERONI Library Organizer", &err);
            return ExitCode::FAILURE;
        }
    };

    // 2. Resolve and validate config.toml.
    let config_path = match resolve_config_path(cli.config.as_deref()) {
        Ok(p) => p,
        Err(err) => {
            win_platform::show_startup_error_dialog(
                "CERBERONI Library Organizer - Configuracion faltante",
                &format!(
                    "No se encontro config.toml.\n\n{err}\n\nColoca config.toml junto al ejecutable, en %APPDATA%\\CERBERONI\\library-organizer\\config.toml, o pasa --config <ruta>."
                ),
            );
            return ExitCode::FAILURE;
        }
    };

    let config = match Config::load(&config_path).and_then(|c| {
        c.validate(true)?;
        Ok(c)
    }) {
        Ok(c) => c,
        Err(err) => {
            win_platform::show_startup_error_dialog(
                "CERBERONI Library Organizer - Error de configuracion",
                &format!("Error en '{}':\n\n{err}", config_path.display()),
            );
            return ExitCode::FAILURE;
        }
    };

    #[cfg(windows)]
    let _ = ensure_toast_aumid_registered();

    // 3. Initialize rolling file logs + bounded 300-line in-memory ring buffer.
    let log_ring = Arc::new(LogRingBuffer::new(DEFAULT_LOG_RING_CAPACITY));
    let repaint_hook_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let log_dir = config.effective_log_dir();
    let _log_guard = init_tray_logging(
        &log_dir,
        Arc::clone(&log_ring),
        Arc::clone(&repaint_hook_slot),
    );

    info!(
        config_path = %config_path.display(),
        "starting library-organizer-tray"
    );

    // 4. Start background daemon controller (reusing 100% of library-organizer core logic).
    let controller = match DaemonController::start(config_path, config, None, None) {
        Ok(ctrl) => ctrl,
        Err(err) => {
            error!(error = %err, "failed to start daemon controller");
            win_platform::show_startup_error_dialog(
                "CERBERONI Library Organizer - Error de inicio",
                &err,
            );
            return ExitCode::FAILURE;
        }
    };

    let controller_for_app = Arc::clone(&controller);
    let log_ring_for_app = Arc::clone(&log_ring);
    let explicit_config = cli.config;

    // 5. Launch eframe hidden in the system tray (visible = false).
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CERBERONI | Library Organizer")
            .with_inner_size([640.0, 460.0])
            .with_min_inner_size([560.0, 400.0])
            .with_visible(false)
            .with_icon(build_window_icon()),
        ..Default::default()
    };

    let run_result = eframe::run_native(
        "CERBERONI Library Organizer",
        native_options,
        Box::new(move |cc| {
            let app = TrayGuiApp::new(
                cc,
                controller_for_app,
                log_ring_for_app,
                explicit_config,
                single_instance,
                repaint_hook_slot,
            )
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
            Ok(Box::new(app))
        }),
    );

    controller.shutdown();

    if let Err(err) = run_result {
        error!(error = %err, "eframe runtime exited with error");
        win_platform::show_startup_error_dialog(
            "CERBERONI Library Organizer - Error grafico",
            &format!("No se pudo iniciar la interfaz grafica: {err}"),
        );
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_32x32_rgba_icons_for_all_four_states() {
        let states = [
            TrayVisualState::Waiting,
            TrayVisualState::Idle,
            TrayVisualState::Syncing,
            TrayVisualState::Error,
        ];

        let mut buffers = Vec::new();
        for state in states {
            let rgba = generate_tray_rgba(state);
            assert_eq!(rgba.len(), 32 * 32 * 4);
            // Center pixel must be fully opaque
            let center_idx = (16 * 32 + 16) * 4;
            assert_eq!(rgba[center_idx + 3], 255);
            // Corner pixel must be transparent (circular emblem)
            assert_eq!(rgba[3], 0);
            assert!(build_tray_icon(state).is_ok());
            buffers.push(rgba);
        }

        // All four states produce visually distinct icons
        for i in 0..buffers.len() {
            for j in (i + 1)..buffers.len() {
                assert_ne!(buffers[i], buffers[j]);
            }
        }
    }

    #[test]
    fn formats_tooltip_and_byte_sizes_cleanly() {
        let mut snap = DaemonSnapshot::default();
        snap.status = DaemonStatus::Idle;
        snap.last_sync_time = Some("14:35:00".to_string());
        let tip = format_tooltip(&snap);
        assert!(tip.contains("Activo y en reposo"));
        assert!(tip.contains("14:35:00"));

        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
