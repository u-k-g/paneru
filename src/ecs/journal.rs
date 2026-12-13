//! Sanitized diagnostic flight recorder (`journal.jsonl`) and `paneru doctor`
//! summary generator.
//!
//! Records startup/exit markers, 30-minute snapshots, user `markwrong`
//! markers, Secure Event Input holds, and model-vs-screen frame disagreements
//! lasting at least 3 seconds. Entries contain bundle IDs, window IDs, and
//! frames only — never window titles or `AXDocument` paths. Rotates at 4 MiB
//! to `journal.jsonl.1` with mode `0600`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bevy::app::AppExit;
use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::query::{Has, Without};
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Commands, Query, Res, ResMut};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::commands::Command;
use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::{FrameActivity, Windows};
use crate::ecs::parking::{ParkedWindowJournal, SavedOrigin};
use crate::ecs::state::{PaneruState, SavedRect};
use crate::ecs::{
    Position, RepositionMarker, ResizeMarker, SecureInputState, SpawnCommandsExt, Unmanaged,
};
use crate::events::Event;
use crate::manager::{Application, Display, Origin, Window};
use crate::platform::WinID;

pub const JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub const MAX_JOURNAL_BYTES: u64 = 4 * 1024 * 1024;
const DRIFT_THRESHOLD_PX: i32 = 4;
const DRIFT_CONFIRM_DURATION: Duration = Duration::from_secs(3);

/// Sanitized window record (no title or document path).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalWindow {
    pub window_id: WinID,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_index: Option<u32>,
    pub floating: bool,
    pub model_origin: SavedOrigin,
    pub os_frame: SavedRect,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalEvent {
    Startup {
        displays: usize,
        windows: usize,
    },
    Exit {
        parked_remaining: usize,
    },
    Snapshot {
        reason: String,
        windows: Vec<JournalWindow>,
    },
    WrongMarker {
        windows: Vec<JournalWindow>,
    },
    SecureInput {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_name: Option<String>,
    },
    DriftDetected {
        window_id: WinID,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_id: Option<String>,
        model_origin: SavedOrigin,
        os_origin: SavedOrigin,
        duration_secs: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalRecord {
    pub ts_unix_secs: u64,
    #[serde(flatten)]
    pub event: JournalEvent,
}

/// Bevy resource managing sanitized diagnostic journal appends and drift tracking.
#[derive(Resource, Default, Debug)]
pub struct FlightJournal {
    path: Option<PathBuf>,
    max_bytes: u64,
    startup_logged: bool,
    drift_since: HashMap<WinID, Instant>,
    drift_reported: HashSet<WinID>,
}

impl FlightJournal {
    #[must_use]
    pub fn default_file_path() -> PathBuf {
        let mut path = PaneruState::default_state_file_path();
        path.set_file_name(JOURNAL_FILE_NAME);
        path
    }

    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self::with_max_bytes(path, MAX_JOURNAL_BYTES)
    }

    #[must_use]
    pub fn with_max_bytes(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path: Some(path),
            max_bytes: max_bytes.max(1024),
            startup_logged: false,
            drift_since: HashMap::new(),
            drift_reported: HashSet::new(),
        }
    }

    pub fn append(&self, event: JournalEvent) {
        let ts_unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.append_at(ts_unix_secs, event);
    }

    pub fn append_at(&self, ts_unix_secs: u64, event: JournalEvent) {
        let Some(path) = &self.path else {
            return;
        };
        let record = JournalRecord {
            ts_unix_secs,
            event,
        };
        let Ok(mut line) = serde_json::to_string(&record) else {
            return;
        };
        line.push('\n');
        if let Err(err) = append_rotating_0600(path, line.as_bytes(), self.max_bytes) {
            warn!("failed to append to diagnostic journal: {err}");
        }
    }

    /// Updates per-window drift tracking and returns the elapsed seconds once
    /// a window's model origin has disagreed with its OS origin for at least
    /// [`DRIFT_CONFIRM_DURATION`]. Emits at most once per drift episode.
    pub fn observe_drift(
        &mut self,
        window_id: WinID,
        model_origin: Origin,
        os_origin: Origin,
        now: Instant,
    ) -> Option<u64> {
        let drifty = (model_origin.x - os_origin.x).abs() > DRIFT_THRESHOLD_PX
            || (model_origin.y - os_origin.y).abs() > DRIFT_THRESHOLD_PX;
        if !drifty {
            self.drift_since.remove(&window_id);
            self.drift_reported.remove(&window_id);
            return None;
        }
        let started = *self.drift_since.entry(window_id).or_insert(now);
        let elapsed = now.saturating_duration_since(started);
        if elapsed >= DRIFT_CONFIRM_DURATION && self.drift_reported.insert(window_id) {
            return Some(elapsed.as_secs());
        }
        None
    }

    pub fn retain_live_windows(&mut self, live: &HashSet<WinID>) {
        self.drift_since.retain(|id, _| live.contains(id));
        self.drift_reported.retain(|id| live.contains(id));
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

fn append_rotating_0600(path: &Path, line: &[u8], max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64) > max_bytes
    {
        let backup = rotated_path(path);
        let _ = fs::rename(path, &backup);
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(line)
}

/// Summary produced by `paneru doctor`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DoctorSummary {
    pub records_read: usize,
    pub malformed_lines: usize,
    pub startups: usize,
    pub exits: usize,
    pub snapshots: usize,
    pub wrong_markers: usize,
    pub secure_input_holds: usize,
    pub secure_input_holders: BTreeSet<String>,
    pub drift_events: usize,
    pub drift_by_bundle: BTreeMap<String, usize>,
}

impl DoctorSummary {
    #[must_use]
    pub fn render(&self, path: &Path, hours: Option<u64>) -> String {
        let mut out = String::new();
        let scope = hours.map_or_else(|| "all time".to_owned(), |h| format!("last {h} hour(s)"));
        let _ = writeln!(out, "Paneru Doctor ({scope})");
        let _ = writeln!(out, "Journal: {}", path.display());
        let _ = writeln!(
            out,
            "Records: {} (malformed skipped: {})",
            self.records_read, self.malformed_lines
        );
        let _ = writeln!(
            out,
            "Lifecycle: {} startup(s), {} clean exit(s), {} snapshot(s)",
            self.startups, self.exits, self.snapshots
        );
        let _ = writeln!(out, "Wrong markers: {}", self.wrong_markers);
        let _ = writeln!(out, "Secure Input holds: {}", self.secure_input_holds);
        if !self.secure_input_holders.is_empty() {
            let holders: Vec<&str> = self
                .secure_input_holders
                .iter()
                .map(String::as_str)
                .collect();
            let _ = writeln!(out, "  Holders: {}", holders.join(", "));
        }
        let _ = writeln!(
            out,
            "Model/screen drift anomalies (>=3s): {}",
            self.drift_events
        );
        for (bundle, count) in &self.drift_by_bundle {
            let _ = writeln!(out, "  {bundle}: {count}");
        }
        out
    }
}

/// Reads `journal.jsonl.1` (if present) and `journal.jsonl`, summarizing
/// events within the last `hours` (or all time when `None`).
#[must_use]
pub fn summarize_journal(path: &Path, hours: Option<u64>, now_unix_secs: u64) -> DoctorSummary {
    let cutoff = hours.map(|h| now_unix_secs.saturating_sub(h.saturating_mul(3600)));
    let mut summary = DoctorSummary::default();

    for file_path in [rotated_path(path), path.to_path_buf()] {
        let Ok(contents) = fs::read_to_string(&file_path) else {
            continue;
        };
        for line in contents.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<JournalRecord>(trimmed) else {
                summary.malformed_lines += 1;
                continue;
            };
            if cutoff.is_some_and(|min_ts| record.ts_unix_secs < min_ts) {
                continue;
            }
            summary.records_read += 1;
            match record.event {
                JournalEvent::Startup { .. } => summary.startups += 1,
                JournalEvent::Exit { .. } => summary.exits += 1,
                JournalEvent::Snapshot { .. } => summary.snapshots += 1,
                JournalEvent::WrongMarker { .. } => summary.wrong_markers += 1,
                JournalEvent::SecureInput {
                    active: true,
                    holder_name,
                } => {
                    summary.secure_input_holds += 1;
                    if let Some(name) = holder_name {
                        summary.secure_input_holders.insert(name);
                    }
                }
                JournalEvent::SecureInput { active: false, .. } => {}
                JournalEvent::DriftDetected { bundle_id, .. } => {
                    summary.drift_events += 1;
                    let key = bundle_id.unwrap_or_else(|| "unknown".to_owned());
                    *summary.drift_by_bundle.entry(key).or_insert(0) += 1;
                }
            }
        }
    }
    summary
}

fn collect_sanitized_windows(
    workspaces: &Query<&LayoutStrip>,
    windows: &Windows,
    positions: &Query<&Position>,
    unmanaged: &Query<&Unmanaged>,
    apps: &Query<&Application>,
) -> Vec<JournalWindow> {
    let mut virtual_map: HashMap<Entity, u32> = HashMap::new();
    for strip in workspaces {
        for entity in strip.all_windows() {
            virtual_map.insert(entity, strip.virtual_index);
        }
    }

    windows
        .iter()
        .map(|(window, entity)| {
            let bundle_id = windows
                .find_parent(window.id())
                .and_then(|(_, _, parent)| apps.get(parent).ok())
                .and_then(|app| app.bundle_id());
            let frame = window.frame();
            let model_origin = positions.get(entity).map_or(frame.min, |p| p.0);
            JournalWindow {
                window_id: window.id(),
                bundle_id,
                virtual_index: virtual_map.get(&entity).copied(),
                floating: matches!(unmanaged.get(entity), Ok(Unmanaged::Floating)),
                model_origin: model_origin.into(),
                os_frame: SavedRect {
                    min_x: frame.min.x,
                    min_y: frame.min.y,
                    max_x: frame.max.x,
                    max_y: frame.max.y,
                },
            }
        })
        .collect()
}

pub fn record_startup_journal(
    mut journal: ResMut<FlightJournal>,
    displays: Query<&Display>,
    workspaces: Query<&LayoutStrip>,
    windows: Windows,
    positions: Query<&Position>,
    unmanaged: Query<&Unmanaged>,
    apps: Query<&Application>,
) {
    if journal.startup_logged {
        return;
    }
    journal.startup_logged = true;
    let display_count = displays.iter().count();
    let window_list =
        collect_sanitized_windows(&workspaces, &windows, &positions, &unmanaged, &apps);
    journal.append(JournalEvent::Startup {
        displays: display_count,
        windows: window_list.len(),
    });
    journal.append(JournalEvent::Snapshot {
        reason: "startup".to_owned(),
        windows: window_list,
    });
}

#[must_use]
pub fn needs_startup_journal(journal: Option<Res<FlightJournal>>) -> bool {
    journal.is_some_and(|j| !j.startup_logged)
}

pub fn record_periodic_snapshot(
    journal: Res<FlightJournal>,
    workspaces: Query<&LayoutStrip>,
    windows: Windows,
    positions: Query<&Position>,
    unmanaged: Query<&Unmanaged>,
    apps: Query<&Application>,
) {
    let window_list =
        collect_sanitized_windows(&workspaces, &windows, &positions, &unmanaged, &apps);
    journal.append(JournalEvent::Snapshot {
        reason: "periodic".to_owned(),
        windows: window_list,
    });
}

pub fn record_secure_input_journal(
    journal: Res<FlightJournal>,
    secure_input: Res<SecureInputState>,
) {
    journal.append(JournalEvent::SecureInput {
        active: secure_input.active,
        holder_name: secure_input.holder_name.clone(),
    });
}

type SteadyManagedWindows<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static Window, &'static Position),
    (
        Without<Unmanaged>,
        Without<RepositionMarker>,
        Without<ResizeMarker>,
    ),
>;

#[allow(clippy::too_many_arguments)]
pub fn detect_model_screen_drift(
    mut journal: ResMut<FlightJournal>,
    activity: FrameActivity,
    drag: Res<crate::ecs::drag::WindowDrag>,
    windows: SteadyManagedWindows,
    all_windows: Windows,
    apps: Query<&Application>,
) {
    if activity.has_layout_motion() {
        return;
    }
    let now = Instant::now();
    let mut live_ids = HashSet::new();
    for (entity, window, position) in &windows {
        let wid = window.id();
        live_ids.insert(wid);
        if drag.holds(entity) {
            continue;
        }
        let os_origin = window.frame().min;
        if let Some(duration_secs) = journal.observe_drift(wid, position.0, os_origin, now) {
            let bundle_id = all_windows
                .find_parent(wid)
                .and_then(|(_, _, parent)| apps.get(parent).ok())
                .and_then(|app| app.bundle_id());
            journal.append(JournalEvent::DriftDetected {
                window_id: wid,
                bundle_id,
                model_origin: position.0.into(),
                os_origin: os_origin.into(),
                duration_secs,
            });
        }
    }
    journal.retain_live_windows(&live_ids);
}

#[allow(clippy::too_many_arguments)]
pub fn handle_mark_wrong(
    mut events: MessageReader<Event>,
    journal: Res<FlightJournal>,
    workspaces: Query<&LayoutStrip>,
    windows: Windows,
    positions: Query<&Position>,
    unmanaged: Query<&Unmanaged>,
    apps: Query<&Application>,
    mut commands: Commands,
) {
    let triggered = events.read().any(|event| {
        matches!(
            event,
            Event::Command {
                command: Command::MarkWrong
            }
        )
    });
    if !triggered {
        return;
    }
    let window_list =
        collect_sanitized_windows(&workspaces, &windows, &positions, &unmanaged, &apps);
    journal.append(JournalEvent::WrongMarker {
        windows: window_list,
    });
    commands.flash_message(
        "Diagnostic snapshot recorded (journal.jsonl)".to_owned(),
        3.0,
    );
}

pub fn record_exit_journal(
    mut exit_events: MessageReader<AppExit>,
    journal: Res<FlightJournal>,
    parked: Option<Res<ParkedWindowJournal>>,
    _strips: Query<Has<LayoutStrip>>,
) {
    if exit_events.read().next().is_some() {
        let parked_remaining = usize::from(parked.is_some_and(|p| !p.is_empty()));
        journal.append(JournalEvent::Exit { parked_remaining });
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn temp_journal(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("paneru-journal-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(JOURNAL_FILE_NAME)
    }

    #[test]
    fn rotates_at_size_limit_and_summarizes_both_files_with_time_filter() {
        let path = temp_journal("rotate");
        let journal = FlightJournal::with_max_bytes(path.clone(), 1024);

        // Write enough records at t = 1000..1010 to trigger one rotation into .1
        // while keeping all 10 records across `.1` and the active journal.
        for idx in 0..10u64 {
            journal.append_at(
                1000 + idx,
                JournalEvent::DriftDetected {
                    window_id: i32::try_from(idx).unwrap(),
                    bundle_id: Some("com.example.slow".to_owned()),
                    model_origin: SavedOrigin { x: 0, y: 24 },
                    os_origin: SavedOrigin { x: 200, y: 24 },
                    duration_secs: 4,
                },
            );
        }
        assert!(rotated_path(&path).exists());
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Add recent records at t = 100_000.
        journal.append_at(
            100_000,
            JournalEvent::SecureInput {
                active: true,
                holder_name: Some("1Password".to_owned()),
            },
        );
        journal.append_at(
            100_010,
            JournalEvent::WrongMarker {
                windows: vec![JournalWindow {
                    window_id: 9,
                    bundle_id: Some("com.apple.Safari".to_owned()),
                    virtual_index: Some(0),
                    floating: false,
                    model_origin: SavedOrigin { x: 0, y: 24 },
                    os_frame: SavedRect {
                        min_x: 0,
                        min_y: 24,
                        max_x: 800,
                        max_y: 624,
                    },
                }],
            },
        );

        // Privacy check: neither file contains title or document keys.
        for p in [rotated_path(&path), path.clone()] {
            let text = fs::read_to_string(&p).unwrap();
            assert!(!text.contains("\"title\""));
            assert!(!text.contains("\"document\""));
        }

        // Full history includes both rotated and active files.
        let all = summarize_journal(&path, None, 100_100);
        assert_eq!(all.drift_events, 10);
        assert_eq!(all.secure_input_holds, 1);
        assert_eq!(all.wrong_markers, 1);
        assert!(all.secure_input_holders.contains("1Password"));

        // 1-hour filter at t = 100_100 excludes the t = 1000..1024 drift records.
        let recent = summarize_journal(&path, Some(1), 100_100);
        assert_eq!(recent.drift_events, 0);
        assert_eq!(recent.secure_input_holds, 1);
        assert_eq!(recent.wrong_markers, 1);
        let report = recent.render(&path, Some(1));
        assert!(report.contains("Secure Input holds: 1"));
        assert!(report.contains("1Password"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn drift_requires_three_continuous_seconds_and_fires_once_per_episode() {
        let mut journal = FlightJournal::default();
        let t0 = Instant::now();
        let model = Origin::new(100, 24);
        let drifted = Origin::new(300, 24);

        // Under 3s -> not reported.
        assert_eq!(journal.observe_drift(5, model, drifted, t0), None);
        assert_eq!(
            journal.observe_drift(5, model, drifted, t0 + Duration::from_secs(2)),
            None
        );
        // At >= 3s -> reported once.
        assert_eq!(
            journal.observe_drift(5, model, drifted, t0 + Duration::from_secs(3)),
            Some(3)
        );
        // Subsequent ticks in same episode -> suppressed.
        assert_eq!(
            journal.observe_drift(5, model, drifted, t0 + Duration::from_secs(10)),
            None
        );
        // Converging clears episode; a new 3s drift later fires again.
        assert_eq!(
            journal.observe_drift(5, model, model, t0 + Duration::from_secs(11)),
            None
        );
        assert_eq!(
            journal.observe_drift(5, model, drifted, t0 + Duration::from_secs(12)),
            None
        );
        assert_eq!(
            journal.observe_drift(5, model, drifted, t0 + Duration::from_secs(15)),
            Some(3)
        );
    }
}
