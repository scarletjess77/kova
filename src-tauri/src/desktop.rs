//! Desktop: the tray icon and its menu, and the main window.

use std::sync::Arc;

use kova_core::options::Mode;
use kova_engine::store::{Profile, Settings};
use kova_engine::{Engine, Status};
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::plugin::TauriPlugin;
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Emitter, Manager, WebviewWindow, Wry};
use tauri_plugin_window_state::{AppHandleExt, StateFlags};

use crate::i18n::{self, tr};

/// What is remembered of the main window: where it was, how big, and whether maximized.
/// Not whether it was visible: that is for `setup` to decide, so a start in the tray stays
/// in the tray.
const REMEMBERED: StateFlags = StateFlags::SIZE.union(StateFlags::POSITION).union(StateFlags::MAXIMIZED);

pub fn window_state() -> TauriPlugin<Wry> {
    tauri_plugin_window_state::Builder::new().with_state_flags(REMEMBERED).build()
}

/// Write the window's place down now. The plugin does it as Kova exits, which an update's
/// installer doesn't let happen. Done on the main thread, with no worker waiting there (see
/// `refresh_tray`): the plugin holds a lock while it asks about the window, and the
/// window's own events take that lock on the main thread.
pub async fn save_window_state(app: &AppHandle) {
    let (done, saved) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || {
        if let Err(e) = handle.save_window_state(REMEMBERED) {
            tracing::warn!("could not save the window's place: {e}");
        }
        let _ = done.send(());
    }) {
        tracing::warn!("could not schedule saving the window's place: {e}");
        return;
    }
    let _ = saved.await;
}

/// Whether enough of the title bar of a window at `x`, `y`, `width` wide, is on one of the
/// monitors (`left, top, width, height`) to drag the window by. All in physical pixels.
fn reachable((x, y, width): (i32, i32, u32), monitors: &[(i32, i32, u32, u32)]) -> bool {
    let edge = |from: i32, length: u32| from.saturating_add_unsigned(length);
    monitors.iter().any(|&(left, top, wide, high)| {
        let across = edge(x, width).min(edge(left, wide)).saturating_sub(x.max(left));
        // A few pixels above the top and the title bar can still be taken hold of.
        across >= 100 && y >= top.saturating_sub(16) && y < edge(top, high).saturating_sub(32)
    })
}

/// Where a window of `size` (`frame` of it the border and title bar) goes in the middle of
/// the room at `x`, `y`, `wide` by `high`: its place, and its size inside the frame, no
/// bigger than fits.
fn centred((x, y, wide, high): (i32, i32, u32, u32), size: (u32, u32), frame: (u32, u32)) -> ((i32, i32), (u32, u32)) {
    let (width, height) = (size.0.min(wide), size.1.min(high));
    let place = (x.saturating_add_unsigned((wide - width) / 2), y.saturating_add_unsigned((high - height) / 2));
    (place, (width.saturating_sub(frame.0), height.saturating_sub(frame.1)))
}

/// The remembered place may be on a monitor that is gone or has changed, which leaves the
/// window's own title bar (the only thing to drag it by) out of reach: then it goes to the
/// middle of the primary monitor, no bigger than fits there.
fn keep_on_screen(w: &WebviewWindow) {
    if w.is_maximized().unwrap_or(false) {
        return;
    }
    let (Ok(at), Ok(size), Ok(monitors)) = (w.outer_position(), w.outer_size(), w.available_monitors()) else { return };
    let monitors: Vec<_> = monitors.iter().map(|m| (m.position().x, m.position().y, m.size().width, m.size().height)).collect();
    if monitors.is_empty() || reachable((at.x, at.y, size.width), &monitors) {
        return;
    }
    let (Ok(Some(m)), Ok(inner)) = (w.primary_monitor(), w.inner_size()) else {
        let _ = w.center();
        return;
    };
    let area = m.work_area();
    let frame = (size.width.saturating_sub(inner.width), size.height.saturating_sub(inner.height));
    let (place, fits) = centred((area.position.x, area.position.y, area.size.width, area.size.height), (size.width, size.height), frame);
    // Moved there first: a monitor of another scale resizes a window that arrives.
    let _ = w.set_position(tauri::PhysicalPosition::new(place.0, place.1));
    let _ = w.set_size(tauri::PhysicalSize::new(fits.0, fits.1));
    let _ = w.set_position(tauri::PhysicalPosition::new(place.0, place.1));
}

/// Create the tray icon and show the window unless Kova starts in the tray.
pub fn setup(app: &App, engine: &Arc<Engine>) -> tauri::Result<()> {
    let handle = app.handle().clone();
    let menu = tray_menu(&handle, &engine.status(), &engine.settings(), &engine.profiles(), None)?;
    TrayIconBuilder::with_id("main")
        .icon(app.default_window_icon().cloned().expect("bundled icon"))
        .tooltip("Kova")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, e| on_menu(app, e.id().as_ref()))
        .on_tray_icon_event(|tray, e| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                show_main(tray.app_handle());
            }
        })
        .build(app)?;
    if let Some(w) = app.get_webview_window("main") {
        keep_on_screen(&w);
    }
    let minimized = std::env::args().any(|a| a == "--minimized") || engine.settings().start_minimized;
    if minimized {
        crate::note_window_shown(false);
    } else {
        show_main(&handle);
    }
    Ok(())
}

/// Most entries a submenu lists; a subscription with hundreds of servers stays usable.
const MAX_ITEMS: usize = 40;

/// The main group's name, current choice and members, while connected.
type Choices = Option<(String, String, Vec<String>)>;

fn tray_menu(app: &AppHandle, st: &Status, s: &Settings, profiles: &[Profile], servers: Choices) -> tauri::Result<Menu<Wry>> {
    let l = i18n::lang(s);
    let t = |en| tr(l, en, &[]);
    let toggle = MenuItem::with_id(app, "toggle", t(if st.running { "Disconnect" } else { "Connect" }), !st.busy, None::<&str>)?;
    let m = s.core.mode;
    let rule = CheckMenuItem::with_id(app, "mode-rule", t("Rule"), true, m == Mode::Rule, None::<&str>)?;
    let global = CheckMenuItem::with_id(app, "mode-global", t("Global"), true, m == Mode::Global, None::<&str>)?;
    let direct = CheckMenuItem::with_id(app, "mode-direct", t("Direct"), true, m == Mode::Direct, None::<&str>)?;
    let mode = Submenu::with_items(app, t("Routing mode"), true, &[&rule, &global, &direct])?;
    let sys = CheckMenuItem::with_id(app, "sysproxy", t("System proxy"), true, s.system_proxy, None::<&str>)?;
    let tun = CheckMenuItem::with_id(app, "tun", t("TUN mode"), true, s.core.tun.enabled, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", t("Open Kova"), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", t("Quit Kova"), true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle])?;
    // Disconnected, with the core left for direct connections.
    if let Some(n) = st.draining {
        let n = n.to_string();
        menu.append(&MenuItem::with_id(app, "disconnect-now", tr(l, "Disconnect now (direct connections open: {})", &[&n]), true, None::<&str>)?)?;
    }
    // Picking a server or a profile without opening the window.
    if let Some((_, now, all)) = servers.filter(|(_, _, all)| all.len() > 1) {
        let items = all.iter().take(MAX_ITEMS).map(|n| CheckMenuItem::with_id(app, format!("node:{n}"), n, true, *n == now, None::<&str>)).collect::<tauri::Result<Vec<_>>>()?;
        let refs: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = items.iter().map(|i| i as _).collect();
        menu.append(&Submenu::with_items(app, t("Server"), true, &refs)?)?;
    }
    if profiles.len() > 1 {
        let items = profiles.iter().take(MAX_ITEMS).map(|p| CheckMenuItem::with_id(app, format!("profile:{}", p.id), &p.name, true, s.active_profile.as_deref() == Some(p.id.as_str()), None::<&str>)).collect::<tauri::Result<Vec<_>>>()?;
        let refs: Vec<&dyn tauri::menu::IsMenuItem<Wry>> = items.iter().map(|i| i as _).collect();
        menu.append(&Submenu::with_items(app, t("Profile"), true, &refs)?)?;
    }
    for item in [&sep1 as &dyn tauri::menu::IsMenuItem<Wry>, &mode, &sys, &tun, &sep2, &show, &quit] {
        menu.append(item)?;
    }
    Ok(menu)
}

pub fn refresh_tray(app: &AppHandle) {
    // The server list comes from the running core, so the menu is built once it answers.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let engine = app.state::<Arc<Engine>>().inner().clone();
        let servers = if engine.status().running { engine.main_choices().await } else { None };
        // The tray is changed on the main thread, and nothing here waits for it. A worker
        // that waits there keeps the tasks it has just woken from running, such as the
        // next in line for the engine's lock, which the main thread itself takes on exit:
        // both then wait for ever.
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || set_tray(&handle, &engine, servers));
    });
}

fn set_tray(app: &AppHandle, engine: &Engine, servers: Choices) {
    let (st, s) = (engine.status(), engine.settings());
    if let Some(tray) = app.tray_by_id("main") {
        if let Ok(menu) = tray_menu(app, &st, &s, &engine.profiles(), servers) {
            let _ = tray.set_menu(Some(menu));
        }
        let l = i18n::lang(&s);
        let tip = match st.draining {
            Some(n) => tr(l, "Kova: disconnecting, direct connections open: {}", &[&n.to_string()]),
            None if st.running => tr(l, "Kova: connected ({})", &[st.core.map(|c| c.label()).unwrap_or("")]),
            None => tr(l, "Kova: disconnected", &[]),
        };
        let _ = tray.set_tooltip(Some(tip));
    }
}

/// Take the tray icon off screen, or put it back. It keeps its menu and tooltip, and the
/// changes made to them meanwhile. Waits for the main thread, so not for a worker of the
/// async runtime (see `refresh_tray`).
#[cfg(windows)]
pub fn set_tray_visible(app: &AppHandle, visible: bool) {
    if let Some(tray) = app.tray_by_id("main")
        && let Err(e) = tray.set_visible(visible)
    {
        tracing::warn!("could not {} the tray icon: {e}", if visible { "show" } else { "hide" });
    }
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        crate::note_window_shown(true);
    }
}

/// Hide the window to the tray when it is in front, otherwise bring it there.
pub fn toggle_main(app: &AppHandle) {
    let in_front = app.get_webview_window("main").is_some_and(|w| {
        w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false) && w.is_focused().unwrap_or(false)
    });
    if in_front {
        window_action(app, "hide");
    } else {
        show_main(app);
    }
}

pub fn window_action(app: &AppHandle, action: &str) {
    let Some(w) = app.get_webview_window("main") else { return };
    let _ = match action {
        "minimize" => w.minimize().inspect(|_| crate::note_window_shown(false)),
        "maximize" => w.is_maximized().and_then(|m| if m { w.unmaximize() } else { w.maximize() }),
        "hide" => w.hide().inspect(|_| crate::note_window_shown(false)),
        _ => Ok(()),
    };
}

fn on_menu(app: &AppHandle, id: &str) {
    let app = app.clone();
    let id = id.to_string();
    tauri::async_runtime::spawn(async move {
        let engine = app.state::<Arc<Engine>>().inner().clone();
        let mut s = engine.settings();
        let result = match id.as_str() {
            "toggle" => {
                if engine.status().running { engine.disconnect().await } else { engine.start().await }
            }
            "disconnect-now" => {
                engine.end_draining().await;
                Ok(())
            }
            "mode-rule" | "mode-global" | "mode-direct" => {
                s.core.mode = match id.as_str() {
                    "mode-global" => Mode::Global,
                    "mode-direct" => Mode::Direct,
                    _ => Mode::Rule,
                };
                engine.update_settings(s).await
            }
            "sysproxy" => {
                s.system_proxy = !s.system_proxy;
                engine.update_settings(s).await
            }
            "tun" => {
                s.core.tun.enabled = !s.core.tun.enabled;
                engine.update_settings(s).await
            }
            "show" => {
                show_main(&app);
                Ok(())
            }
            other if other.starts_with("node:") => match engine.main_choices().await {
                Some((group, _, _)) => engine.select(&group, &other["node:".len()..]).await,
                None => Ok(()),
            },
            other if other.starts_with("profile:") => engine.set_active_profile(&other["profile:".len()..]).await,
            "quit" => {
                crate::quit_app(&app, &engine).await;
                return;
            }
            _ => Ok(()),
        };
        if let Err(e) = result {
            let _ = app.emit("toast", e.to_string());
        }
        let _ = app.emit("settings-changed", engine.settings());
        refresh_tray(&app);
    });
}

#[cfg(test)]
mod tests {
    use super::{centred, reachable};

    #[test]
    fn a_window_brought_back_fits_the_monitor_it_goes_to() {
        let room = (-1920, 40, 1920, 1040);
        assert_eq!(centred(room, (1020, 740), (20, 40)), ((-1470, 190), (1000, 700)));
        assert_eq!(centred(room, (3000, 2000), (20, 40)), ((-1920, 40), (1900, 1000)));
    }

    #[test]
    fn a_window_out_of_reach_is_noticed() {
        // A laptop screen, with a second one that was to its right.
        let both = [(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        let one = &both[..1];
        assert!(reachable((100, 100, 1200), one));
        assert!(reachable((2000, 100, 1200), &both));
        assert!(!reachable((2000, 100, 1200), one), "its monitor is gone");
        assert!(reachable((-1000, 0, 1200), one), "200 pixels of the title bar still show");
        assert!(!reachable((-1150, 0, 1200), one), "too little of it shows");
        assert!(!reachable((100, -300, 1200), one), "the title bar is above the screen");
        assert!(reachable((100, -8, 1200), one));
        assert!(!reachable((100, 1070, 1200), one), "below the screen");
        // A monitor left of the primary one has negative places.
        assert!(reachable((-1800, 50, 1200), &[(-1920, 0, 1920, 1080)]));
        assert!(!reachable((i32::MAX - 10, i32::MIN, u32::MAX), one));
    }
}
