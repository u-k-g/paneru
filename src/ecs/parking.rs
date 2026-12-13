//! Write-ahead persistence and crash recovery for off-screen parked windows.
//!
//! Hidden virtual workspaces and inactive tabs are parked at a display corner
//! sliver (`bounds.max - PARKED_STRIP_SLIVER`). Before moving a window into a
//! parked position, its original on-screen frame is written atomically to
//! `parked-windows.json` (mode `0600`). Entries are removed only after
//! on-screen restoration is confirmed, so a crash, `SIGKILL`, or unresponsive
//! app on exit leaves enough state to bring stranded windows back on the next
//! launch.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bevy::ecs::entity::Entity;
use bevy::ecs::query::{Added, Changed, Has, Or, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Populated, Query, Res, ResMut};
use bevy::math::IRect;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::ecs::layout::{LayoutStrip, PARKED_STRIP_SLIVER};
use crate::ecs::state::PaneruState;
use crate::ecs::{
    ActiveDisplayMarker, ActiveWorkspaceMarker, ParkedTabMarker, Position, SpawnCommandsExt,
    Unmanaged,
};
use crate::manager::{Display, Origin, Size, Window};
use crate::platform::{Pid, WinID};

pub const PARKED_WINDOWS_FILE_NAME: &str = "parked-windows.json";
const PARKED_CORNER_MARGIN: i32 = PARKED_STRIP_SLIVER + 16;
/// Window during which an app that just had a parked window restored stays
/// eligible for off-screen modal dialog rescue.
const RECENT_RESTORE_WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedOrigin {
    pub x: i32,
    pub y: i32,
}

impl From<Origin> for SavedOrigin {
    fn from(origin: Origin) -> Self {
        Self {
            x: origin.x,
            y: origin.y,
        }
    }
}

impl From<SavedOrigin> for Origin {
    fn from(origin: SavedOrigin) -> Self {
        Self::new(origin.x, origin.y)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSize {
    pub width: i32,
    pub height: i32,
}

impl From<Size> for SavedSize {
    fn from(size: Size) -> Self {
        Self {
            width: size.x,
            height: size.y,
        }
    }
}

impl From<SavedSize> for Size {
    fn from(size: SavedSize) -> Self {
        Self::new(size.width, size.height)
    }
}

/// Persisted pre-park frame for a single window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParkedWindowEntry {
    pub window_id: WinID,
    pub pid: Pid,
    pub origin: SavedOrigin,
    pub size: SavedSize,
    pub parked_at_unix_secs: u64,
}

impl ParkedWindowEntry {
    #[must_use]
    pub fn from_frame(window_id: WinID, pid: Pid, frame: IRect) -> Self {
        let parked_at_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self {
            window_id,
            pid,
            origin: frame.min.into(),
            size: frame.size().into(),
            parked_at_unix_secs,
        }
    }

    #[must_use]
    pub fn frame(&self) -> IRect {
        let min = Origin::from(self.origin);
        let size = Size::from(self.size);
        IRect::from_corners(min, min + size)
    }
}

/// Write-ahead journal of off-screen parked windows.
///
/// When `path` is `None` (in-memory tests), entries are still tracked in memory
/// without touching the filesystem.
#[derive(Resource, Default, Debug)]
pub struct ParkedWindowJournal {
    path: Option<PathBuf>,
    entries: HashMap<WinID, ParkedWindowEntry>,
    recently_restored_apps: HashMap<Pid, Instant>,
    needs_startup_recovery: bool,
}

impl ParkedWindowJournal {
    #[must_use]
    pub fn default_file_path() -> PathBuf {
        let mut path = PaneruState::default_state_file_path();
        path.set_file_name(PARKED_WINDOWS_FILE_NAME);
        path
    }

    /// Loads `parked-windows.json` from `path`, salvaging readable array
    /// elements and quarantining corrupt ones to mode-`0600` `.corrupt*.json`.
    #[must_use]
    pub fn load_from_file(path: PathBuf) -> Self {
        let mut journal = Self {
            path: Some(path.clone()),
            entries: HashMap::new(),
            recently_restored_apps: HashMap::new(),
            needs_startup_recovery: false,
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            return journal;
        };
        if raw.trim().is_empty() {
            return journal;
        }
        if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(&raw)
        {
            let mut corrupt = Vec::new();
            for item in items {
                match serde_json::from_value::<ParkedWindowEntry>(item.clone()) {
                    Ok(entry) if entry.size.width > 0 && entry.size.height > 0 => {
                        journal.entries.insert(entry.window_id, entry);
                    }
                    _ => corrupt.push(item),
                }
            }
            if !corrupt.is_empty() {
                if let Ok(payload) = serde_json::to_string_pretty(&corrupt) {
                    quarantine_corrupt(&path, &payload);
                }
                warn!(
                    count = corrupt.len(),
                    "quarantined unreadable entries from {}",
                    path.display()
                );
            }
        } else {
            quarantine_corrupt(&path, &raw);
            warn!(
                "quarantined malformed parked-windows journal at {}",
                path.display()
            );
        }
        journal.needs_startup_recovery = !journal.entries.is_empty();
        journal
    }

    #[must_use]
    pub fn has_file_backing(&self) -> bool {
        self.path.is_some()
    }

    #[must_use]
    pub fn contains(&self, window_id: WinID) -> bool {
        self.entries.contains_key(&window_id)
    }

    #[must_use]
    pub fn get(&self, window_id: WinID) -> Option<&ParkedWindowEntry> {
        self.entries.get(&window_id)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records a window's pre-park frame before moving it off-screen and
    /// persists atomically. Existing entries are kept so repeated reparks do
    /// not overwrite the original on-screen coordinates with a parked sliver.
    pub fn record_before_park(
        &mut self,
        window_id: WinID,
        pid: Pid,
        pre_park_frame: IRect,
    ) -> bool {
        if self.entries.contains_key(&window_id) {
            return true;
        }
        if pre_park_frame.width() <= 0 || pre_park_frame.height() <= 0 {
            return false;
        }
        let entry = ParkedWindowEntry::from_frame(window_id, pid, pre_park_frame);
        self.entries.insert(window_id, entry);
        if self.persist().is_err() {
            self.entries.remove(&window_id);
            return false;
        }
        true
    }

    /// Removes a window's recovery entry only after on-screen restoration is
    /// confirmed. Rolls back in memory if persistence fails.
    pub fn confirm_restored(&mut self, window_id: WinID) -> bool {
        let Some(removed) = self.entries.remove(&window_id) else {
            return true;
        };
        if self.persist().is_err() {
            self.entries.insert(window_id, removed);
            return false;
        }
        if removed.pid > 0 {
            self.recently_restored_apps
                .insert(removed.pid, Instant::now());
        }
        true
    }

    /// Returns `true` if `pid` currently owns a parked window or had one
    /// restored within [`RECENT_RESTORE_WINDOW`].
    #[must_use]
    pub fn has_parked_or_recently_restored_app(&self, pid: Pid, now: Instant) -> bool {
        if pid <= 0 {
            return false;
        }
        if self.entries.values().any(|entry| entry.pid == pid) {
            return true;
        }
        self.recently_restored_apps
            .get(&pid)
            .is_some_and(|at| now.saturating_duration_since(*at) < RECENT_RESTORE_WINDOW)
    }

    pub fn prune_recently_restored(&mut self, now: Instant) {
        self.recently_restored_apps
            .retain(|_, at| now.saturating_duration_since(*at) < RECENT_RESTORE_WINDOW);
    }

    /// Drops entries for windows that no longer exist on the system.
    pub fn prune_missing(&mut self, live_ids: &[WinID]) {
        let before = self.entries.len();
        self.entries.retain(|id, _| live_ids.contains(id));
        if self.entries.len() != before {
            let _ = self.persist();
        }
    }

    fn persist(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut entries: Vec<&ParkedWindowEntry> = self.entries.values().collect();
        entries.sort_by_key(|entry| entry.window_id);
        let payload = serde_json::to_string_pretty(&entries)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        write_atomic_0600(path, payload.as_bytes())
    }
}

/// Run condition gating [`recover_orphaned_parked_windows`] to a single post-init pass.
#[must_use]
pub fn has_pending_startup_recovery(journal: Option<Res<ParkedWindowJournal>>) -> bool {
    journal.is_some_and(|j| j.needs_startup_recovery)
}

/// One-shot post-initialization recovery for windows left parked off-screen by
/// a prior crash or incomplete quit. Windows that were intentionally restored
/// into a hidden virtual workspace keep their entries until shown.
pub fn recover_orphaned_parked_windows(
    mut journal: ResMut<ParkedWindowJournal>,
    displays: Query<&Display>,
    strips: Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    mut windows: Query<
        (bevy::ecs::entity::Entity, &mut Window, Has<ParkedTabMarker>),
        Without<Unmanaged>,
    >,
    mut commands: Commands,
) {
    journal.needs_startup_recovery = false;
    if journal.is_empty() {
        return;
    }

    let display_bounds: Vec<IRect> = displays.iter().map(Display::bounds).collect();
    if display_bounds.is_empty() {
        return;
    }

    let live_ids: Vec<WinID> = windows.iter().map(|(_, w, _)| w.id()).collect();
    journal.prune_missing(&live_ids);

    for (entity, mut window, parked_tab) in &mut windows {
        let wid = window.id();
        let Some(entry) = journal.get(wid).cloned() else {
            continue;
        };
        let on_hidden_strip = strips
            .iter()
            .any(|(strip, active)| !active && strip.contains(entity));
        if on_hidden_strip || parked_tab {
            continue;
        }
        let current = window.frame();
        if !is_parked_origin(current.min, &display_bounds) {
            journal.confirm_restored(wid);
            continue;
        }
        if let Some(target) = clamp_restored_origin(entry.frame(), &display_bounds) {
            info!(
                window_id = wid,
                ?target,
                "recovering orphaned parked window from previous session"
            );
            window.reposition(target);
            commands.snap_entity_position(entity, target);
            let arrived = window.update_frame().ok().map_or(target, |rect| rect.min);
            if !is_parked_origin(arrived, &display_bounds) {
                journal.confirm_restored(wid);
            }
        }
    }
}

/// Returns `true` when `origin` lies at or past a display's parked sliver edge
/// and is not visibly seated on another attached display.
#[must_use]
pub fn is_parked_origin(origin: Origin, displays: &[IRect]) -> bool {
    if displays.is_empty() {
        return false;
    }
    let seated_on_any = displays.iter().any(|b| {
        origin.x >= b.min.x
            && origin.x < b.max.x - PARKED_CORNER_MARGIN
            && origin.y >= b.min.y
            && origin.y < b.max.y - PARKED_CORNER_MARGIN
    });
    if seated_on_any {
        return false;
    }
    displays.iter().any(|b| {
        origin.x >= b.max.x - PARKED_CORNER_MARGIN || origin.y >= b.max.y - PARKED_CORNER_MARGIN
    })
}

/// Computes a safe on-screen origin for restoring a saved frame, falling back
/// to the primary display if the original display is no longer attached.
#[must_use]
pub fn clamp_restored_origin(saved_frame: IRect, displays: &[IRect]) -> Option<Origin> {
    let primary = *displays.first()?;
    let center = saved_frame.center();
    let target = displays
        .iter()
        .copied()
        .find(|b| {
            center.x >= b.min.x && center.x < b.max.x && center.y >= b.min.y && center.y < b.max.y
        })
        .unwrap_or(primary);

    let width = saved_frame.width().min(target.width()).max(1);
    let height = saved_frame.height().min(target.height()).max(1);
    let max_x = (target.max.x - width).max(target.min.x);
    let max_y = (target.max.y - height).max(target.min.y);
    Some(Origin::new(
        saved_frame.min.x.clamp(target.min.x, max_x),
        saved_frame.min.y.clamp(target.min.y, max_y),
    ))
}

/// Returns `true` for dialog, sheet, drawer, or floating-panel roles/subroles
/// that macOS or cross-platform toolkits can center over a parked parent window.
#[must_use]
pub fn is_modal_or_dialog(role: Option<&str>, subrole: Option<&str>) -> bool {
    matches!(role, Some("AXSheet" | "AXDrawer"))
        || matches!(
            subrole,
            Some("AXDialog" | "AXSystemDialog" | "AXFloatingWindow" | "AXSheet")
        )
}

/// If `dialog_frame` is stranded off-screen or parked in a corner sliver (less
/// than half its area visible on any display), returns a centered origin on
/// `active_display`. Returns `None` when the dialog is already visibly on screen.
#[must_use]
pub fn rescue_dialog_origin(
    dialog_frame: IRect,
    displays: &[IRect],
    active_display: IRect,
) -> Option<Origin> {
    let dialog_area =
        i64::from(dialog_frame.width().max(0)) * i64::from(dialog_frame.height().max(0));
    if dialog_area == 0 || displays.is_empty() {
        return None;
    }

    let max_visible_area = displays
        .iter()
        .map(|display| {
            let overlap = dialog_frame.intersect(*display);
            i64::from(overlap.width().max(0)) * i64::from(overlap.height().max(0))
        })
        .max()
        .unwrap_or(0);

    let stranded =
        is_parked_origin(dialog_frame.min, displays) || max_visible_area * 2 < dialog_area;
    if !stranded {
        return None;
    }

    let size = dialog_frame.size();
    let centered = Origin::new(
        active_display.min.x + (active_display.width() - size.x) / 2,
        active_display.min.y + (active_display.height() - size.y) / 2,
    );
    let max_x =
        (active_display.max.x - size.x.min(active_display.width())).max(active_display.min.x);
    let max_y =
        (active_display.max.y - size.y.min(active_display.height())).max(active_display.min.y);
    Some(Origin::new(
        centered.x.clamp(active_display.min.x, max_x),
        centered.y.clamp(active_display.min.y, max_y),
    ))
}

type FloatingCandidates<'w, 's> = Populated<
    'w,
    's,
    (
        Entity,
        &'static Window,
        &'static Position,
        &'static Unmanaged,
    ),
    Or<(Added<Unmanaged>, Changed<Position>)>,
>;

/// Rescues unmanaged off-screen modal dialogs and sheets spawned over a parked
/// parent window onto the active display.
pub fn rescue_offscreen_modals(
    candidates: FloatingCandidates,
    displays: Query<(&Display, Has<ActiveDisplayMarker>)>,
    strips: Query<(&LayoutStrip, Has<ActiveWorkspaceMarker>)>,
    parked_windows: Query<(Entity, &Window, Has<ParkedTabMarker>), Without<Unmanaged>>,
    mut journal: ResMut<ParkedWindowJournal>,
    mut commands: Commands,
) {
    let now = Instant::now();
    journal.prune_recently_restored(now);

    let mut display_bounds = Vec::new();
    let mut active_bounds = None;
    for (display, is_active) in &displays {
        let bounds = display.bounds();
        if is_active {
            active_bounds = Some(bounds);
        }
        display_bounds.push(bounds);
    }
    let Some(active_display) = active_bounds.or_else(|| display_bounds.first().copied()) else {
        return;
    };

    // Collect PIDs with currently parked windows lazily only if any floating
    // candidate is actually stranded off-screen.
    let mut parked_pids: Option<HashSet<Pid>> = None;

    for (entity, window, position, unmanaged) in &candidates {
        if !matches!(unmanaged, Unmanaged::Floating) {
            continue;
        }
        let size = window.frame().size();
        let live_frame = IRect::from_corners(position.0, position.0 + size);
        let Some(target) = rescue_dialog_origin(live_frame, &display_bounds, active_display) else {
            continue;
        };

        let Ok(pid) = window.pid() else {
            continue;
        };
        let app_has_parked = journal.has_parked_or_recently_restored_app(pid, now) || {
            let pids = parked_pids.get_or_insert_with(|| {
                let mut set = HashSet::new();
                for (win_entity, win, parked_tab) in &parked_windows {
                    let on_hidden_strip = strips
                        .iter()
                        .any(|(strip, active)| !active && strip.contains(win_entity));
                    if (on_hidden_strip || parked_tab)
                        && let Ok(p) = win.pid()
                    {
                        set.insert(p);
                    }
                }
                set
            });
            pids.contains(&pid)
        };
        if !app_has_parked {
            continue;
        }

        let role = window.role().ok();
        let subrole = window.subrole().ok();
        if !is_modal_or_dialog(role.as_deref(), subrole.as_deref()) {
            continue;
        }

        info!(
            window_id = window.id(),
            pid,
            ?live_frame,
            ?target,
            "rescuing off-screen modal dialog onto active display"
        );
        commands.snap_entity_position(entity, target);
    }
}

fn quarantine_corrupt(path: &Path, contents: &str) {
    let mut candidate = path.with_extension("corrupt.json");
    let mut suffix = 2u32;
    while candidate.exists() && suffix < 100 {
        candidate = path.with_extension(format!("corrupt.{suffix}.json"));
        suffix += 1;
    }
    if let Err(err) = write_atomic_0600(&candidate, contents.as_bytes()) {
        warn!("failed to write corrupt journal quarantine: {err}");
    } else {
        info!(
            "wrote corrupt parked-windows quarantine to {}",
            candidate.display()
        );
    }
}

pub(crate) fn write_atomic_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("paneru-parking-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(PARKED_WINDOWS_FILE_NAME)
    }

    #[test]
    fn write_ahead_persists_with_0600_and_does_not_overwrite_original_frame() {
        let path = temp_path("write-ahead");
        let mut journal = ParkedWindowJournal::load_from_file(path.clone());
        let original = IRect::new(120, 60, 920, 760);
        let parked_sliver = IRect::new(1910, 1070, 2710, 1770);

        assert!(journal.record_before_park(42, 1000, original));
        // Repeated repark must preserve the original on-screen frame.
        assert!(journal.record_before_park(42, 1000, parked_sliver));

        let perms = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(perms, 0o600);

        let reloaded = ParkedWindowJournal::load_from_file(path.clone());
        assert_eq!(reloaded.get(42).unwrap().frame(), original);

        let mut reloaded = reloaded;
        assert!(reloaded.confirm_restored(42));
        assert!(!reloaded.contains(42));
        let after_restore = ParkedWindowJournal::load_from_file(path.clone());
        assert!(after_restore.is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn salvages_valid_array_entries_and_quarantines_corrupt_ones() {
        let path = temp_path("salvage");
        let raw = r#"[
            {"window_id": 7, "pid": 123, "origin": {"x": 50, "y": 40}, "size": {"width": 800, "height": 600}, "parked_at_unix_secs": 1},
            {"window_id": "bad"},
            {"window_id": 8, "pid": 123, "origin": {"x": 0, "y": 0}, "size": {"width": 0, "height": 0}, "parked_at_unix_secs": 1}
        ]"#;
        fs::write(&path, raw).unwrap();

        let journal = ParkedWindowJournal::load_from_file(path.clone());
        assert!(journal.contains(7));
        assert!(!journal.contains(8));
        assert!(path.with_extension("corrupt.json").exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn quarantines_non_array_corrupt_file_without_panicking() {
        let path = temp_path("non-array");
        fs::write(&path, "{not valid json").unwrap();

        let journal = ParkedWindowJournal::load_from_file(path.clone());
        assert!(journal.is_empty());
        assert!(path.with_extension("corrupt.json").exists());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parked_origin_detection_respects_adjacent_displays() {
        let main = IRect::new(0, 0, 1920, 1080);
        let right = IRect::new(1920, 0, 3840, 1080);
        let displays = [main, right];

        // Seated on the right display is NOT parked even though x >= main.max.x.
        assert!(!is_parked_origin(Origin::new(1940, 40), &displays));
        // Parked at the far bottom-right sliver of the right display IS parked.
        assert!(is_parked_origin(Origin::new(3830, 1070), &displays));
        // Parked below the bottom edge of the main display IS parked.
        assert!(is_parked_origin(Origin::new(100, 1070), &displays));
    }

    #[test]
    fn unplugged_display_falls_back_to_primary_on_restore() {
        let primary = IRect::new(0, 24, 1440, 900);
        let saved_on_external = IRect::new(2200, 100, 3000, 700);
        let restored = clamp_restored_origin(saved_on_external, &[primary]).unwrap();
        assert_eq!(restored, Origin::new(640, 100));
    }

    #[test]
    fn modal_rescue_centers_offscreen_dialogs_and_ignores_visible_ones() {
        let display = IRect::new(0, 24, 1920, 1080);

        assert!(is_modal_or_dialog(Some("AXWindow"), Some("AXDialog")));
        assert!(is_modal_or_dialog(Some("AXSheet"), None));
        assert!(!is_modal_or_dialog(
            Some("AXWindow"),
            Some("AXStandardWindow")
        ));

        // Dialog spawned over a parked parent at the bottom-right sliver.
        let parked_dialog = IRect::new(1910, 1070, 2310, 1270);
        let rescued = rescue_dialog_origin(parked_dialog, &[display], display).unwrap();
        assert_eq!(rescued, Origin::new(760, 452));

        // Dialog already visibly on screen must not be moved.
        let visible_dialog = IRect::new(500, 300, 900, 500);
        assert_eq!(
            rescue_dialog_origin(visible_dialog, &[display], display),
            None
        );
    }

    #[test]
    fn recently_restored_app_stays_eligible_within_grace_window() {
        let mut journal = ParkedWindowJournal::default();
        let frame = IRect::new(100, 100, 500, 500);
        assert!(journal.record_before_park(11, 777, frame));
        assert!(journal.has_parked_or_recently_restored_app(777, Instant::now()));
        assert!(journal.confirm_restored(11));

        let now = Instant::now();
        assert!(journal.has_parked_or_recently_restored_app(777, now));
        assert!(!journal.has_parked_or_recently_restored_app(
            777,
            now + RECENT_RESTORE_WINDOW + Duration::from_secs(1)
        ));
    }
}
