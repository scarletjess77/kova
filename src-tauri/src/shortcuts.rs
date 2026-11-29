//! The user's own global shortcuts (desktop): connect or disconnect, and show or hide the
//! window. None is set until the user records one. They are registered here, in the app;
//! the window gets only the commands below and no permission to register keys itself.
//! Kept in `shortcuts.json` in the data folder, apart from the settings: they belong to
//! this computer's keyboard, not in a backup that moves to another.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kova_engine::{Engine, Error};
use serde::{Deserialize, Serialize};
use tauri::plugin::TauriPlugin;
use tauri::{AppHandle, Emitter, Manager, State, Wry};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// What the Connect button does: connect, or disconnect when connected.
    Connect,
    /// Show the window, or hide it to the tray when it is in front.
    Window,
}

/// The combinations as saved, such as `control+alt+KeyK`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Saved {
    connect: Option<String>,
    window: Option<String>,
}

impl Saved {
    fn get(&self, action: Action) -> Option<&str> {
        match action {
            Action::Connect => self.connect.as_deref(),
            Action::Window => self.window.as_deref(),
        }
    }

    fn set(&mut self, action: Action, keys: Option<String>) {
        match action {
            Action::Connect => self.connect = keys,
            Action::Window => self.window = keys,
        }
    }
}

/// What the window shows.
#[derive(Debug, Serialize)]
pub struct View {
    connect: Option<String>,
    window: Option<String>,
    /// Saved, but the system would not give it to Kova (another program has it).
    failed: Vec<Action>,
    /// A Wayland session, where a program can't take keys for the whole desktop.
    wayland: bool,
}

struct Current {
    saved: Saved,
    failed: Vec<Action>,
}

pub struct Shortcuts {
    path: PathBuf,
    current: Mutex<Current>,
    /// Which action each registered combination (by id) stands for. Apart from `current`,
    /// which is held while registering: the handler must never wait for that.
    registered: Mutex<Vec<(u32, Action)>>,
    /// A connect or disconnect started by the shortcut is still going.
    toggling: AtomicBool,
}

const INVALID: &str = "That key combination can't be used as a shortcut";
const NO_MODIFIER: &str = "A shortcut needs Ctrl, Alt, or the Windows or Command key together with another key";
const SAME: &str = "That combination is already used by the other shortcut";
const TAKEN: &str = "That combination is taken by another program or by the system. Choose another one";

/// A combination a user may set: one that ordinary typing can't produce.
fn parse(keys: &str) -> Result<Shortcut, &'static str> {
    let shortcut: Shortcut = keys.parse().map_err(|_| INVALID)?;
    // F13 to F24 are on no ordinary keyboard: people bind them to spare keys.
    let spare = matches!(
        shortcut.key,
        Code::F13 | Code::F14 | Code::F15 | Code::F16 | Code::F17 | Code::F18 | Code::F19 | Code::F20 | Code::F21 | Code::F22 | Code::F23 | Code::F24
    );
    if !spare && !shortcut.mods.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER) {
        return Err(NO_MODIFIER);
    }
    Ok(shortcut)
}

/// `saved` with `keys` (`None` clears it) for `action`, in its usual spelling.
fn changed(saved: &Saved, action: Action, keys: Option<&str>) -> Result<Saved, &'static str> {
    let mut new = saved.clone();
    let Some(keys) = keys else {
        new.set(action, None);
        return Ok(new);
    };
    let shortcut = parse(keys)?;
    let other = match action {
        Action::Connect => Action::Window,
        Action::Window => Action::Connect,
    };
    if saved.get(other).and_then(|k| parse(k).ok()).is_some_and(|o| o.id() == shortcut.id()) {
        return Err(SAME);
    }
    new.set(action, Some(shortcut.into_string()));
    Ok(new)
}

fn load(path: &Path) -> Saved {
    let Ok(bytes) = std::fs::read(path) else { return Saved::default() };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        tracing::warn!("{} is unreadable ({e}); no shortcuts are set", path.display());
        Saved::default()
    })
}

fn release(app: &AppHandle) {
    app.state::<Shortcuts>().registered.lock().unwrap().clear();
    if let Err(e) = app.global_shortcut().unregister_all() {
        tracing::warn!("could not release the global shortcuts: {e}");
    }
}

/// Register exactly the combinations of `saved`; returns the actions that did not get theirs.
fn register(app: &AppHandle, saved: &Saved) -> Vec<Action> {
    release(app);
    let mut failed = Vec::new();
    for action in [Action::Connect, Action::Window] {
        let Some(keys) = saved.get(action) else { continue };
        let result = parse(keys).map_err(String::from).and_then(|s| {
            // Known to the handler before the first key press can arrive.
            app.state::<Shortcuts>().registered.lock().unwrap().push((s.id(), action));
            app.global_shortcut().register(s).map_err(|e| {
                app.state::<Shortcuts>().registered.lock().unwrap().retain(|(id, _)| *id != s.id());
                e.to_string()
            })
        });
        if let Err(e) = result {
            tracing::warn!("could not register the shortcut {keys}: {e}");
            failed.push(action);
        }
    }
    failed
}

/// The plugin, with the one handler for every shortcut.
pub fn plugin() -> TauriPlugin<Wry> {
    tauri_plugin_global_shortcut::Builder::new()
        .with_handler(|app, shortcut, event| {
            if event.state != ShortcutState::Pressed {
                return;
            }
            let action = app.state::<Shortcuts>().registered.lock().unwrap().iter().find(|(id, _)| *id == shortcut.id()).map(|(_, a)| *a);
            match action {
                Some(Action::Connect) => toggle_connection(app),
                Some(Action::Window) => crate::desktop::toggle_main(app),
                None => {}
            }
        })
        .build()
}

/// Register what the user saved, if anything. Call on the main thread, from `setup`.
pub fn setup(app: &AppHandle, data_dir: &Path) {
    let path = data_dir.join("shortcuts.json");
    let saved = load(&path);
    app.manage(Shortcuts {
        path,
        current: Mutex::new(Current { saved: saved.clone(), failed: Vec::new() }),
        registered: Mutex::default(),
        toggling: AtomicBool::new(false),
    });
    if saved != Saved::default() {
        let failed = register(app, &saved);
        app.state::<Shortcuts>().current.lock().unwrap().failed = failed;
    }
}

/// What the Connect button does. A press while one is still being carried out is dropped,
/// as the button takes none then: a second disconnect would end the connections that were
/// being kept alive.
fn toggle_connection(app: &AppHandle) {
    if app.state::<Shortcuts>().toggling.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let engine = app.state::<Arc<Engine>>().inner().clone();
        let status = engine.status();
        let result = if status.busy {
            Ok(())
        } else if status.running {
            engine.disconnect().await
        } else {
            engine.start().await
        };
        app.state::<Shortcuts>().toggling.store(false, Ordering::SeqCst);
        if let Err(e) = result {
            let _ = app.emit("toast", e.to_string());
        }
        crate::desktop::refresh_tray(&app);
    });
}

fn view(current: &Current) -> View {
    View {
        connect: current.saved.connect.clone(),
        window: current.saved.window.clone(),
        failed: current.failed.clone(),
        wayland: cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some(),
    }
}

// The commands are not `async`: they then run on the main thread, where shortcuts have to
// be registered.

#[tauri::command]
pub fn get_shortcuts(shortcuts: State<'_, Shortcuts>) -> View {
    view(&shortcuts.current.lock().unwrap())
}

#[tauri::command]
pub fn set_shortcut(app: AppHandle, action: Action, keys: Option<String>) -> Result<View, Error> {
    let shortcuts = app.state::<Shortcuts>();
    let mut current = shortcuts.current.lock().unwrap();
    let new = match changed(&current.saved, action, keys.as_deref()) {
        Ok(new) => new,
        Err(why) => {
            current.failed = register(&app, &current.saved);
            return Err(Error::Other(why.into()));
        }
    };
    let failed = register(&app, &new);
    if keys.is_some() && failed.contains(&action) {
        // What was there before stays.
        current.failed = register(&app, &current.saved);
        return Err(Error::Other(TAKEN.into()));
    }
    let json = serde_json::to_vec_pretty(&new).expect("serialisable");
    if let Err(e) = kova_engine::store::write_atomic(&shortcuts.path, &json) {
        current.failed = register(&app, &current.saved);
        return Err(e.into());
    }
    *current = Current { saved: new, failed };
    Ok(view(&current))
}

/// While the window records a combination, Kova's own are let go: the system would
/// otherwise act on them and the window would never see the keys.
#[tauri::command]
pub fn pause_shortcuts(app: AppHandle, paused: bool) {
    let shortcuts = app.state::<Shortcuts>();
    let mut current = shortcuts.current.lock().unwrap();
    if paused {
        release(&app);
    } else {
        current.failed = register(&app, &current.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shortcut_needs_more_than_typing() {
        for keys in ["Control+Alt+KeyK", "Alt+F4", "Super+Digit1", "control+shift+ArrowUp", "F13", "Shift+F24"] {
            assert!(parse(keys).is_ok(), "{keys}");
        }
        for keys in ["KeyK", "Shift+KeyK", "F5", "Space", "Shift+Digit1"] {
            assert_eq!(parse(keys), Err(NO_MODIFIER), "{keys}");
        }
        for keys in ["", "Control", "Control+Alt", "Control+KeyK+KeyL", "Control+Nonsense"] {
            assert_eq!(parse(keys), Err(INVALID), "{keys}");
        }
    }

    #[test]
    fn two_actions_never_share_a_combination() {
        let none = Saved::default();
        let one = changed(&none, Action::Connect, Some("Ctrl+Alt+K")).unwrap();
        assert_eq!(one.get(Action::Connect), Some("control+alt+KeyK"));
        assert_eq!(changed(&one, Action::Window, Some("alt+control+KeyK")), Err(SAME));
        // The same one again for the same action is fine, and clearing it frees it.
        assert_eq!(changed(&one, Action::Connect, Some("control+alt+KeyK")), Ok(one.clone()));
        let two = changed(&one, Action::Window, Some("Control+Alt+KeyW")).unwrap();
        let cleared = changed(&two, Action::Connect, None).unwrap();
        assert_eq!((cleared.get(Action::Connect), cleared.get(Action::Window)), (None, Some("control+alt+KeyW")));
        assert!(changed(&cleared, Action::Window, Some("Control+Alt+KeyK")).is_ok());
    }

    #[test]
    fn nothing_is_set_until_the_user_sets_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shortcuts.json");
        assert_eq!(load(&path), Saved::default());
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), Saved::default());
        std::fs::write(&path, r#"{"window":"control+alt+KeyW"}"#).unwrap();
        assert_eq!(load(&path).get(Action::Window), Some("control+alt+KeyW"));
    }
}
