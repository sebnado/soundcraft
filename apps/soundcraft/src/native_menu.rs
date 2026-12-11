//! macOS system menu bar. All actions use the same menu dispatch as the egui host.
use muda::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use soundcraft_ui_egui::{SoundApp, dialogs::recent, menus};
use std::path::Path;
use std::sync::mpsc::{Receiver, channel};

struct Entry {
    item: CheckMenuItem,
    command: Option<String>,
    path: String,
    enabled: bool,
    checked: bool,
}

pub struct NativeMenu {
    menu: Menu,
    entries: Vec<Entry>,
    events: Receiver<MenuEvent>,
    /// Live-synced macOS `File > Open Recent` submenu.
    recent_menu: Option<Submenu>,
    /// Snapshot of `(path, exists)` currently displayed in `recent_menu`.
    recent_snapshot: Vec<(String, bool)>,
    /// When `recent_menu` existence was last checked.
    recent_checked: Option<std::time::Instant>,
    /// When `sync` last walked the entries; see `SYNC_EVERY`.
    last_sync: Option<std::time::Instant>,
}

/// `sync` walks every menu leaf (~500), so it runs a few times a second rather than every frame,
/// and right after a menu click.
const SYNC_EVERY: std::time::Duration = std::time::Duration::from_millis(250);
const RECENT_EXISTS_EVERY: std::time::Duration = std::time::Duration::from_secs(3);

const RECENT_ITEM_PREFIX: &str = "soundcraft.recent.open.";
const RECENT_CLEAR_ID: &str = "soundcraft.recent.clear";

impl NativeMenu {
    /// Called on the UI thread after eframe has created NSApplication.
    pub fn new(app: &SoundApp, ctx: &egui::Context) -> muda::Result<Self> {
        let menu = Menu::new();
        let (tx, events) = channel();
        let mut native =
            Self { menu, entries: Vec::new(), events, recent_menu: None, recent_snapshot: Vec::new(), recent_checked: None, last_sync: None };
        let app_menu = Submenu::new("SoundCraft", true);
        native.add_item(app, &app_menu, "About SoundCraft", "", Some("window.about".into()))?;
        native.add_item(app, &app_menu, "Preferences...", "", Some("setup.preferences".into()))?;
        native.add_item(app, &app_menu, "Session Info", "", Some("window.session_info".into()))?;
        native.add_item(app, &app_menu, "Session Audio Health", "", Some("window.audio_health".into()))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        app_menu.append(&PredefinedMenuItem::services(None))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        // muda's own Hide items take ⌘H and ⌥⌘H, which are Heal Separation and Copy to Send.
        app_menu.append(&MenuItem::with_id("hide", "Hide SoundCraft", true, None))?;
        app_menu.append(&MenuItem::with_id("hide_others", "Hide Others", true, None))?;
        app_menu.append(&PredefinedMenuItem::show_all(None))?;
        app_menu.append(&PredefinedMenuItem::separator())?;
        native.add_item(app, &app_menu, "Quit SoundCraft", "", Some("app.quit".into()))?;
        native.menu.append(&app_menu)?;
        let aliases = menus::ui_aliases();
        for root in menus::tree() {
            let submenu = native.add_branch(app, &root, &aliases)?;
            if root.path == "Window" {
                submenu.append(&PredefinedMenuItem::separator())?;
                native.add_item(app, &submenu, "Waveform Editor", "", Some("window.waveform".into()))?;
                native.add_item(app, &submenu, "Docked Mixer", "", Some("window.docked_mixer".into()))?;
                native.add_item(app, &submenu, "Mix in Separate Window", "", Some("window.mix_separate".into()))?;
            }
            native.menu.append(&submenu)?;
        }
        native.rebuild_recent(app, true);
        native.menu.init_for_nsapp();
        let ctx = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event| {
            if tx.send(event).is_ok() {
                ctx.request_repaint();
            }
        }));
        Ok(native)
    }

    fn add_branch(&mut self, app: &SoundApp, node: &menus::MenuNode, aliases: &[(&str, &str)]) -> muda::Result<Submenu> {
        let submenu = Submenu::new(&node.label, true);
        for child in &node.children {
            if child.children.is_empty() {
                self.add_item(app, &submenu, &child.label, &child.path, menus::command_for_path(&child.path, aliases))?;
            } else {
                submenu.append(&self.add_branch(app, child, aliases)?)?;
            }
            if child.path == "File > Open" {
                let rec = Submenu::new("Open Recent", true);
                submenu.append(&rec)?;
                self.recent_menu = Some(rec);
                self.add_item(app, &submenu, "New Audio File", "", Some("wave.new".into()))?;
                self.add_item(app, &submenu, "Open Audio File…", "", Some("wave.open_audio".into()))?;
            }
            if child.path == "File > Revert Session to Saved..." {
                submenu.append(&PredefinedMenuItem::separator())?;
                self.add_item(app, &submenu, "Save Audio File", "", Some("wave.save".into()))?;
                self.add_item(app, &submenu, "Save Audio File As…", "", Some("wave.save_as".into()))?;
                self.add_item(app, &submenu, "Revert Audio File", "", Some("wave.revert".into()))?;
                submenu.append(&PredefinedMenuItem::separator())?;
            }
        }
        Ok(submenu)
    }

    fn rebuild_recent(&mut self, app: &SoundApp, force: bool) {
        let Some(rec) = &self.recent_menu else { return };
        let now = std::time::Instant::now();
        let list_changed = self.recent_snapshot.len() != app.ui.recent_sessions.len()
            || self.recent_snapshot.iter().zip(&app.ui.recent_sessions).any(|((a, _), b)| a != b);
        let stale = self.recent_checked.is_none_or(|t| now.duration_since(t) >= RECENT_EXISTS_EVERY);
        if !force && !list_changed && !stale {
            return;
        }
        self.recent_checked = Some(now);
        let next: Vec<(String, bool)> = app.ui.recent_sessions.iter().map(|p| (p.clone(), Path::new(p).is_file())).collect();
        if !force && next == self.recent_snapshot {
            return;
        }
        while rec.remove_at(0).is_some() {}
        if next.is_empty() {
            let _ = rec.append(&MenuItem::new("No Recent Sessions", false, None));
        } else {
            for (i, (path, exists)) in next.iter().enumerate() {
                let text = if *exists { recent::label(path) } else { format!("{}  (missing)", recent::label(path)) };
                let id = format!("{RECENT_ITEM_PREFIX}{i}");
                let _ = rec.append(&MenuItem::with_id(id, text, *exists, None));
            }
            let _ = rec.append(&PredefinedMenuItem::separator());
            let _ = rec.append(&MenuItem::with_id(RECENT_CLEAR_ID, "Clear Recent", true, None));
        }
        self.recent_snapshot = next;
    }

    fn add_item(&mut self, app: &SoundApp, parent: &Submenu, label: &str, path: &str, command: Option<String>) -> muda::Result<()> {
        let (enabled, checked) = menus::item_state(app, path, command.as_deref());
        // egui owns keyboard shortcuts, so a key press is dispatched only once.
        let item = CheckMenuItem::new(label, enabled, checked, None);
        parent.append(&item)?;
        self.entries.push(Entry { item, command, path: path.into(), enabled, checked });
        Ok(())
    }

    pub fn process(&mut self, app: &mut SoundApp) {
        while let Ok(event) = self.events.try_recv() {
            // A click changes state (and Cocoa flips the item's check mark): sync on the next pass.
            self.last_sync = None;
            let raw_id = event.id.as_ref();
            if raw_id == RECENT_CLEAR_ID {
                recent::clear_recent(app);
                self.recent_checked = None;
            } else if let Some(idx_str) = raw_id.strip_prefix(RECENT_ITEM_PREFIX)
                && let Ok(idx) = idx_str.parse::<usize>()
                && let Some((path, _)) = self.recent_snapshot.get(idx).cloned()
            {
                recent::open_recent(app, &path);
            } else if (event.id == "hide" || event.id == "hide_others")
                && let Some(mtm) = MainThreadMarker::new()
            {
                let ns = NSApplication::sharedApplication(mtm);
                if event.id == "hide" { ns.hide(None) } else { ns.hideOtherApplications(None) }
            } else if let Some(entry) = self.entries.iter().find(|e| e.item.id() == &event.id)
                && let Some(command) = &entry.command
                && menus::item_state(app, &entry.path, Some(command)).0
            {
                if entry.path.is_empty() && (command.starts_with("window.") || command == "setup.preferences") {
                    // Application-menu window entries open their window rather than toggling it.
                    let _ = app.run(command, serde_json::json!({"value": true}));
                } else {
                    menus::invoke_menu(app, command, &entry.path);
                }
            }
        }
    }

    /// Refresh after engine/control changes; avoid touching Cocoa items with unchanged state.
    pub fn sync(&mut self, app: &SoundApp) {
        let now = std::time::Instant::now();
        if self.last_sync.is_some_and(|t| now.duration_since(t) < SYNC_EVERY) {
            return;
        }
        self.last_sync = Some(now);
        self.rebuild_recent(app, false);
        for entry in &mut self.entries {
            let (enabled, checked) = menus::item_state(app, &entry.path, entry.command.as_deref());
            if let Some(label) = menus::live_label(app, entry.command.as_deref())
                && entry.item.text() != label
            {
                entry.item.set_text(label);
            }
            if enabled != entry.enabled {
                entry.item.set_enabled(enabled);
                entry.enabled = enabled;
            }
            // Cocoa toggles check items on click, including ordinary command items.
            if checked != entry.checked || entry.item.is_checked() != checked {
                entry.item.set_checked(checked);
                entry.checked = checked;
            }
        }
    }
}

impl Drop for NativeMenu {
    fn drop(&mut self) {
        self.menu.remove_for_nsapp();
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
    }
}
