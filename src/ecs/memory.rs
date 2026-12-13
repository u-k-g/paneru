//! Durable local-only relaunch memory for multi-window applications.
//!
//! Window IDs do not survive an application relaunch or reboot. [`WindowMemory`]
//! stores per-bundle window placements (virtual workspace index, column slot,
//! width ratio, floating state, frame, and optional `AXDocument` path and title)
//! strictly in mode-`0600` `window-memory.json`. Titles and document paths are
//! never logged or emitted to diagnostics.
//!
//! Relaunched windows claim remembered slots via a 6-step cascade:
//! 1. Exact `AXDocument` match
//! 2. Exact normalized title match (case-insensitive trimmed)
//! 3. Fuzzy title similarity match (strips leading unread counters and compares segments/tokens)
//! 4. Exact frame match (within [`FRAME_MATCH_TOLERANCE`])
//! 5. Size-only match (within [`FRAME_MATCH_TOLERANCE`])
//! 6. Window creation order

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use bevy::app::AppExit;
use bevy::ecs::entity::Entity;
use bevy::ecs::message::MessageReader;
use bevy::ecs::resource::Resource;
use bevy::ecs::system::{Query, ResMut};
use bevy::math::IRect;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::ecs::layout::LayoutStrip;
use crate::ecs::params::Windows;
use crate::ecs::parking::write_atomic_0600;
use crate::ecs::state::{PaneruState, SavedRect};
use crate::ecs::{Unmanaged, WidthRatio};
use crate::manager::Application;

pub const WINDOW_MEMORY_FILE_NAME: &str = "window-memory.json";
pub const MAX_APPS: usize = 128;
pub const MAX_WINDOWS_PER_APP: usize = 32;
pub const MAX_BUNDLE_ID_LEN: usize = 255;
pub const MAX_DOCUMENT_LEN: usize = 1024;
pub const MAX_TITLE_LEN: usize = 512;
pub const FRAME_MATCH_TOLERANCE: i32 = 8;

/// Saved placement for one window of an application.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RememberedWindow {
    pub virtual_index: u32,
    pub column_index: usize,
    pub floating: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width_ratio: Option<f64>,
    pub frame: SavedRect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct AppMemory {
    last_updated_unix_secs: u64,
    windows: Vec<RememberedWindow>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MemoryFile {
    version: u32,
    apps: HashMap<String, AppMemory>,
}

const MEMORY_VERSION: u32 = 1;

/// Durable per-bundle relaunch placement memory.
#[derive(Resource, Default, Debug)]
pub struct WindowMemory {
    path: Option<PathBuf>,
    apps: HashMap<String, AppMemory>,
    claimed: HashSet<(String, usize)>,
}

impl WindowMemory {
    #[must_use]
    pub fn default_file_path() -> PathBuf {
        let mut path = PaneruState::default_state_file_path();
        path.set_file_name(WINDOW_MEMORY_FILE_NAME);
        path
    }

    /// Loads `window-memory.json` from `path`. Corrupt or unreadable files are
    /// ignored so startup never blocks.
    #[must_use]
    pub fn load_from_file(path: PathBuf) -> Self {
        let mut memory = Self {
            path: Some(path.clone()),
            apps: HashMap::new(),
            claimed: HashSet::new(),
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            return memory;
        };
        if let Ok(file) = serde_json::from_str::<MemoryFile>(&raw)
            && file.version == MEMORY_VERSION
        {
            memory.apps = file.apps;
            memory.enforce_bounds();
        } else if !raw.trim().is_empty() {
            warn!(
                "ignoring malformed window-memory file at {}",
                path.display()
            );
        }
        memory
    }

    /// Records the current set of managed windows for `bundle_id`, replacing
    /// its previous snapshot and resetting session claims for that bundle.
    pub fn record_app(&mut self, bundle_id: &str, mut windows: Vec<RememberedWindow>) {
        let Some(bundle) = sanitize_bounded(bundle_id, MAX_BUNDLE_ID_LEN) else {
            return;
        };
        windows.truncate(MAX_WINDOWS_PER_APP);
        for window in &mut windows {
            window.document = window
                .document
                .as_deref()
                .and_then(|d| sanitize_bounded(d, MAX_DOCUMENT_LEN));
            window.title = window
                .title
                .as_deref()
                .and_then(|t| sanitize_bounded(t, MAX_TITLE_LEN));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.apps.insert(
            bundle.clone(),
            AppMemory {
                last_updated_unix_secs: now,
                windows,
            },
        );
        self.claimed.retain(|(b, _)| b != &bundle);
        self.enforce_bounds();
    }

    /// Claims the best unclaimed remembered placement for a newly spawned
    /// window of `bundle_id` using the 6-step matching cascade.
    pub fn claim_placement(
        &mut self,
        bundle_id: &str,
        document: Option<&str>,
        title: Option<&str>,
        frame: IRect,
    ) -> Option<RememberedWindow> {
        let app = self.apps.get(bundle_id)?;
        let unclaimed: Vec<(usize, &RememberedWindow)> = app
            .windows
            .iter()
            .enumerate()
            .filter(|(idx, _)| !self.claimed.contains(&(bundle_id.to_owned(), *idx)))
            .collect();
        if unclaimed.is_empty() {
            return None;
        }

        let chosen_idx = match_cascade(&unclaimed, document, title, frame)?;
        let result = app.windows.get(chosen_idx)?.clone();
        self.claimed.insert((bundle_id.to_owned(), chosen_idx));
        Some(result)
    }

    /// Persists the current memory table atomically with mode `0600`.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let payload = MemoryFile {
            version: MEMORY_VERSION,
            apps: self.apps.clone(),
        };
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        write_atomic_0600(path, json.as_bytes())
    }

    fn enforce_bounds(&mut self) {
        for app in self.apps.values_mut() {
            app.windows.truncate(MAX_WINDOWS_PER_APP);
        }
        while self.apps.len() > MAX_APPS {
            let Some(oldest) = self
                .apps
                .iter()
                .min_by_key(|(_, app)| app.last_updated_unix_secs)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.apps.remove(&oldest);
        }
    }
}

fn match_cascade(
    candidates: &[(usize, &RememberedWindow)],
    document: Option<&str>,
    title: Option<&str>,
    frame: IRect,
) -> Option<usize> {
    // 1. Exact AXDocument match.
    if let Some(doc) = document.map(str::trim).filter(|d| !d.is_empty())
        && let Some((idx, _)) = candidates
            .iter()
            .find(|(_, w)| w.document.as_deref().map(str::trim) == Some(doc))
    {
        return Some(*idx);
    }

    // 2. Exact normalized title match.
    if let Some(norm_title) = title.and_then(normalized_title) {
        if let Some((idx, _)) = candidates.iter().find(|(_, w)| {
            w.title
                .as_deref()
                .and_then(normalized_title)
                .is_some_and(|saved| saved == norm_title)
        }) {
            return Some(*idx);
        }

        // 3. Fuzzy title similarity match (threshold >= 0.5).
        let best_fuzzy = candidates
            .iter()
            .filter_map(|(idx, w)| {
                let saved = w.title.as_deref()?;
                let score = fuzzy_title_score(title?, saved);
                (score >= 0.5).then_some((*idx, score))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((idx, _)) = best_fuzzy {
            return Some(idx);
        }
    }

    // 4. Exact frame match within FRAME_MATCH_TOLERANCE.
    if let Some((idx, _)) = candidates
        .iter()
        .find(|(_, w)| frames_match(w.frame, frame, FRAME_MATCH_TOLERANCE))
    {
        return Some(*idx);
    }

    // 5. Size-only match within FRAME_MATCH_TOLERANCE.
    if let Some((idx, _)) = candidates
        .iter()
        .find(|(_, w)| sizes_match(w.frame, frame, FRAME_MATCH_TOLERANCE))
    {
        return Some(*idx);
    }

    // 6. Creation order fallback.
    candidates.first().map(|(idx, _)| *idx)
}

fn frames_match(saved: SavedRect, live: IRect, tol: i32) -> bool {
    (saved.min_x - live.min.x).abs() <= tol
        && (saved.min_y - live.min.y).abs() <= tol
        && sizes_match(saved, live, tol)
}

fn sizes_match(saved: SavedRect, live: IRect, tol: i32) -> bool {
    let saved_w = saved.max_x - saved.min_x;
    let saved_h = saved.max_y - saved.min_y;
    (saved_w - live.width()).abs() <= tol && (saved_h - live.height()).abs() <= tol
}

fn sanitize_bounded(input: &str, max_chars: usize) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

fn normalized_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_lowercase())
}

/// Strips leading unread counters like `(3) `, `[12] `, `• `, then computes
/// Jaccard token similarity in `[0.0, 1.0]`.
#[must_use]
pub fn fuzzy_title_score(a: &str, b: &str) -> f64 {
    let tokens_a = title_tokens(a);
    let tokens_b = title_tokens(b);
    if tokens_a.is_empty() || tokens_b.is_empty() {
        return 0.0;
    }
    let intersection = tokens_a.intersection(&tokens_b).count();
    let union = tokens_a.union(&tokens_b).count();
    if union == 0 {
        return 0.0;
    }
    #[allow(clippy::cast_precision_loss)]
    {
        intersection as f64 / union as f64
    }
}

fn title_tokens(raw: &str) -> HashSet<String> {
    let stripped = strip_leading_unread_badge(raw.trim());
    stripped
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|tok| tok.len() >= 2)
        .collect()
}

fn strip_leading_unread_badge(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start();
        if let Some(rest) = trimmed.strip_prefix('(')
            && let Some((inside, after)) = rest.split_once(')')
            && !inside.is_empty()
            && inside.chars().all(|c| c.is_ascii_digit() || c == '+')
        {
            s = after;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some((inside, after)) = rest.split_once(']')
            && !inside.is_empty()
            && inside.chars().all(|c| c.is_ascii_digit() || c == '+')
        {
            s = after;
            continue;
        }
        if let Some(after) = trimmed.strip_prefix('•') {
            s = after;
            continue;
        }
        return trimmed;
    }
}

/// Snapshots current window placements into [`WindowMemory`] and persists to disk.
pub fn snapshot_window_memory(
    mut memory: ResMut<WindowMemory>,
    workspaces: Query<&LayoutStrip>,
    windows: Windows,
    width_ratios: Query<&WidthRatio>,
    unmanaged: Query<&Unmanaged>,
    apps: Query<&Application>,
) {
    let mut by_bundle: HashMap<String, Vec<RememberedWindow>> = HashMap::new();
    let mut seen: HashSet<Entity> = HashSet::new();

    for strip in &workspaces {
        for entity in strip.all_windows() {
            let col_idx = strip.index_of(entity).unwrap_or(0);
            let Some((window, _, app_entity)) = windows
                .get(entity)
                .and_then(|w| windows.find_parent(w.id()))
            else {
                continue;
            };
            let Ok(app) = apps.get(app_entity) else {
                continue;
            };
            let Some(bundle_id) = app.bundle_id() else {
                continue;
            };
            seen.insert(entity);
            let frame = window.frame();
            by_bundle
                .entry(bundle_id)
                .or_default()
                .push(RememberedWindow {
                    virtual_index: strip.virtual_index,
                    column_index: col_idx,
                    floating: false,
                    width_ratio: width_ratios.get(entity).ok().map(|r| r.0),
                    frame: SavedRect {
                        min_x: frame.min.x,
                        min_y: frame.min.y,
                        max_x: frame.max.x,
                        max_y: frame.max.y,
                    },
                    document: window.document(),
                    title: window.title().ok(),
                });
        }
    }

    for (window, entity) in windows.iter() {
        if seen.contains(&entity) {
            continue;
        }
        if !matches!(unmanaged.get(entity), Ok(Unmanaged::Floating)) {
            continue;
        }
        let Some((_, _, parent)) = windows.find_parent(window.id()) else {
            continue;
        };
        let Ok(app) = apps.get(parent) else {
            continue;
        };
        let Some(bundle_id) = app.bundle_id() else {
            continue;
        };
        let frame = window.frame();
        by_bundle
            .entry(bundle_id)
            .or_default()
            .push(RememberedWindow {
                virtual_index: 0,
                column_index: 0,
                floating: true,
                width_ratio: None,
                frame: SavedRect {
                    min_x: frame.min.x,
                    min_y: frame.min.y,
                    max_x: frame.max.x,
                    max_y: frame.max.y,
                },
                document: window.document(),
                title: window.title().ok(),
            });
    }

    for (bundle, list) in by_bundle {
        memory.record_app(&bundle, list);
    }
    if let Err(err) = memory.save() {
        warn!("failed to save window memory: {err}");
    }
}

pub fn save_window_memory_on_exit(
    mut exit_events: MessageReader<AppExit>,
    memory: ResMut<WindowMemory>,
    workspaces: Query<&LayoutStrip>,
    windows: Windows,
    width_ratios: Query<&WidthRatio>,
    unmanaged: Query<&Unmanaged>,
    apps: Query<&Application>,
) {
    if exit_events.read().next().is_some() {
        snapshot_window_memory(memory, workspaces, windows, width_ratios, unmanaged, apps);
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn entry(
        virtual_index: u32,
        document: Option<&str>,
        title: Option<&str>,
        frame: IRect,
    ) -> RememberedWindow {
        RememberedWindow {
            virtual_index,
            column_index: 0,
            floating: false,
            width_ratio: Some(0.5),
            frame: SavedRect {
                min_x: frame.min.x,
                min_y: frame.min.y,
                max_x: frame.max.x,
                max_y: frame.max.y,
            },
            document: document.map(str::to_owned),
            title: title.map(str::to_owned),
        }
    }

    #[test]
    fn six_step_cascade_matches_document_title_fuzzy_frame_size_and_order() {
        let mut memory = WindowMemory::default();
        memory.record_app(
            "com.example.app",
            vec![
                entry(
                    1,
                    Some("file:///Users/me/project-a"),
                    Some("project-a"),
                    IRect::new(0, 24, 800, 900),
                ),
                entry(
                    2,
                    None,
                    Some("(5) Inbox - Mail"),
                    IRect::new(100, 24, 900, 900),
                ),
                entry(
                    3,
                    None,
                    Some("Unrelated Scratch"),
                    IRect::new(300, 50, 900, 650),
                ),
                entry(4, None, Some("Other Tall"), IRect::new(50, 50, 450, 950)),
                entry(
                    5,
                    None,
                    Some("Fallback Window"),
                    IRect::new(10, 10, 210, 210),
                ),
            ],
        );

        // 1. Exact AXDocument beats everything else even if title/frame changed.
        let claimed = memory
            .claim_placement(
                "com.example.app",
                Some("file:///Users/me/project-a"),
                Some("different title"),
                IRect::new(999, 999, 1099, 1099),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 1);

        // 3. Fuzzy title strips unread badge `(12) ` and matches `(5) Inbox - Mail`.
        let claimed = memory
            .claim_placement(
                "com.example.app",
                None,
                Some("(12) Inbox - Mail"),
                IRect::new(999, 999, 1099, 1099),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 2);

        // 4. Exact frame within tolerance (6px off).
        let claimed = memory
            .claim_placement(
                "com.example.app",
                None,
                Some("Brand New Name"),
                IRect::new(304, 53, 904, 653),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 3);

        // 5. Size-only match within tolerance (400x900 moved to a new origin).
        let claimed = memory
            .claim_placement(
                "com.example.app",
                None,
                Some("Something Else"),
                IRect::new(700, 200, 1102, 1098),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 4);

        // 6. Creation order fallback for the last remaining slot.
        let claimed = memory
            .claim_placement(
                "com.example.app",
                None,
                Some("Final"),
                IRect::new(0, 0, 50, 50),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 5);

        // All slots claimed; extra window returns None.
        assert!(
            memory
                .claim_placement("com.example.app", None, None, IRect::new(0, 0, 50, 50))
                .is_none()
        );
    }

    #[test]
    fn persists_with_0600_permissions_and_reloads() {
        let dir = std::env::temp_dir().join(format!("paneru-memory-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(WINDOW_MEMORY_FILE_NAME);

        let mut memory = WindowMemory::load_from_file(path.clone());
        memory.record_app(
            "com.mitchellh.ghostty",
            vec![entry(
                2,
                Some("file:///Users/me/paneru"),
                Some("paneru"),
                IRect::new(0, 24, 960, 1056),
            )],
        );
        memory.save().unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut reloaded = WindowMemory::load_from_file(path);
        let claimed = reloaded
            .claim_placement(
                "com.mitchellh.ghostty",
                Some("file:///Users/me/paneru"),
                None,
                IRect::new(0, 0, 100, 100),
            )
            .unwrap();
        assert_eq!(claimed.virtual_index, 2);

        let _ = fs::remove_dir_all(&dir);
    }
}
