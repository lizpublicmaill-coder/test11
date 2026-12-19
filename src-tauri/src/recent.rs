//! Recent-project workbench.
//!
//! The splash screen shows a list of saved `.ofproj` files with a rendered
//! thumbnail and an editable name. This module owns the small JSON index in the
//! app data directory, generates thumbnails through the compositor, and keeps
//! names in sync with the project files on disk.
//!
//! The index logic itself is split into pure, path-based functions
//! (`read_index_file`, `write_index_file`, `upsert`, `remove_entry`) so it can
//! be unit-tested without a running Tauri app. The `AppHandle`-taking public
//! functions (`record`, `remove`, `list`, ...) are thin wrappers that resolve
//! the index path from the app data directory and delegate.

use openflow_core::Project;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};

/// How many projects the workbench remembers.
pub(crate) const MAX_RECENTS: usize = 12;

/// Serializes read-modify-write cycles on the index. Thumbnail generation runs
/// on a worker thread, so two writers can otherwise race.
static INDEX_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentProject {
    pub path: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration: f64,
    /// Unix seconds. Used to keep the newest project first.
    pub updated_at: u64,
    /// Rendered PNG data URL, filled in lazily by the frontend.
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// Directory of the index file, creating it when missing.
fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// The JSON index lives in the app data directory. (Pure parts of this module
/// take the resolved index path; only the Tauri-facing wrappers resolve it.)
fn index_file(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app_data_dir(app)?.join("recent-projects.json"))
}

/// Whether the index file exists yet. Used to seed the demo only on a truly
/// fresh install, not when the user has emptied the workbench.
fn index_exists(app: &AppHandle) -> bool {
    index_file(app).map(|path| path.exists()).unwrap_or(false)
}

/// Lowercase the path and force Windows-style separators so `C:\Foo` and
/// `c:/foo` refer to the same index key.
pub(crate) fn normalize(path: &str) -> String {
    path.replace('/', "\\").to_ascii_lowercase()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the index file. A missing or corrupt file yields an empty list.
pub(crate) fn read_index_file(path: &Path) -> Vec<RecentProject> {
    let raw = std::fs::read_to_string(path).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Atomically write the index: serialize to a `.tmp` sibling and rename it
/// over the target so a crash mid-write cannot leave a half file behind.
pub(crate) fn write_index_file(path: &Path, entries: &[RecentProject]) -> Result<(), String> {
    let json = serde_json::to_string_pretty(entries).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Insert `entry` into `entries`, replacing any entry with the same normalized
/// path (keeping the existing thumbnail when the new entry has none), sorting
/// newest-first by `updated_at`, and capping the list at `max`. Returns the
/// updated list.
pub(crate) fn upsert(
    mut entries: Vec<RecentProject>,
    mut entry: RecentProject,
    max: usize,
) -> Vec<RecentProject> {
    let key = normalize(&entry.path);
    let existing_thumb = entries
        .iter()
        .find(|existing| normalize(&existing.path) == key)
        .and_then(|existing| existing.thumbnail.clone());
    entries.retain(|existing| normalize(&existing.path) != key);
    if entry.thumbnail.is_none() {
        entry.thumbnail = existing_thumb;
    }
    entries.insert(0, entry);
    // Sort newest-first so `truncate` drops the least recently used project,
    // even if the on-disk index was left out of order (e.g. by a rename).
    entries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    entries.truncate(max);
    entries
}

/// Drop the entry whose normalized path equals `path`, keeping the order of
/// the rest.
pub(crate) fn remove_entry(entries: Vec<RecentProject>, path: &str) -> Vec<RecentProject> {
    let key = normalize(path);
    entries
        .into_iter()
        .filter(|entry| normalize(&entry.path) != key)
        .collect()
}

fn entry_from_project(project: &Project, path: &str, thumbnail: Option<String>) -> RecentProject {
    RecentProject {
        path: path.to_string(),
        name: project.name.clone(),
        width: project.composition.width,
        height: project.composition.height,
        fps: project.composition.fps,
        duration: project.composition.duration,
        updated_at: now_secs(),
        thumbnail,
    }
}

/// Build the starter composition used for new projects and the workbench demo.
///
/// Keeping this in one place means the demo project on the splash screen looks
/// exactly like a freshly created project.
pub fn starter_project(
    name: &str,
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
) -> Project {
    let w = width.clamp(1, 7680);
    let h = height.clamp(1, 4320);
    let fps_val = if fps.is_finite() {
        fps.clamp(1.0, 240.0)
    } else {
        30.0
    };
    let dur = if duration.is_finite() {
        duration.clamp(0.5, 9999.0)
    } else {
        10.0
    };
    let mut project = Project::new(name);
    project.composition.width = w;
    project.composition.height = h;
    project.composition.fps = fps_val;
    project.composition.duration = dur;
    let (fw, fh) = (w as f64, h as f64);

    // Seed a small starter stack so the timeline is immediately useful.
    let mut background = openflow_core::Layer::new("Background", openflow_core::LayerType::Video);
    background.width = fw;
    background.height = fh;
    background.x = fw / 2.0;
    background.y = fh / 2.0;
    background.duration = project.composition.duration;
    background.color = Some("#101820".to_string());

    let mut title = openflow_core::Layer::new("Title Text", openflow_core::LayerType::Text);
    title.x = fw / 2.0;
    title.y = fh / 2.0;
    title.text_content = Some("OPENFLOW".to_string());
    title.font_size = Some(120.0);
    title.color = Some("#00d4aa".to_string());
    title.start_time = 0.5;
    title.duration = 4.0;

    let mut accent = openflow_core::Layer::new("Accent Shape", openflow_core::LayerType::Shape);
    accent.x = fw / 2.0;
    accent.y = fh / 2.0 + 140.0;
    accent.width = 480.0;
    accent.height = 6.0;
    accent.fill = Some("#00d4aa".to_string());
    accent.start_time = 1.0;
    accent.duration = 3.0;
    accent.blend_mode = openflow_core::BlendMode::Screen;

    project.add_layer(background);
    project.add_layer(title);
    project.add_layer(accent);
    project.touch();
    project
}

/// Read a `.ofproj` from disk and resolve relative media paths against its
/// directory. Shared by the open command and the workbench thumbnailer.
pub fn read_project_file(path: &str) -> Result<Project, String> {
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut project: Project = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    // Projects saved by this build store relative media paths; resolve them
    // against the project directory so the rest of the app always sees
    // absolute paths.
    let project_dir = project_directory(path);
    for layer in all_layers_mut(&mut project) {
        let absolute = layer
            .media_path
            .as_deref()
            .map(|media| absolute_media_path(media, &project_dir));
        if let Some(absolute) = absolute {
            layer.media_path = Some(absolute);
        }
    }
    Ok(project)
}

// ─── Portable media paths ────────────────────────────────────────────────────

/// Directory that a `.ofproj` lives in, made absolute so relative media paths
/// resolve consistently even when the saved path itself is relative.
fn project_directory(project_path: &str) -> PathBuf {
    let parent = Path::new(project_path)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty());
    match parent {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf()),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

/// Resolve a stored media path against the project directory. Absolute paths
/// (including Windows drive and UNC paths) are returned unchanged.
fn absolute_media_path(media: &str, base: &Path) -> String {
    let path = Path::new(media);
    if path.is_absolute() {
        media.to_string()
    } else {
        base.join(path).to_string_lossy().to_string()
    }
}

/// Every layer in the project: the main composition followed by each
/// pre-composition.
fn all_layers_mut(project: &mut Project) -> impl Iterator<Item = &mut openflow_core::Layer> {
    project.layers.iter_mut().chain(
        project
            .precomps
            .iter_mut()
            .flat_map(|precomp| precomp.layers.iter_mut()),
    )
}

// ─── AppHandle-facing API ─────────────────────────────────────────────────────

/// Insert or refresh a project in the index, preserving an existing thumbnail
/// when the new call does not have one yet.
pub fn record(app: &AppHandle, project: &Project, path: &str, thumbnail: Option<String>) {
    let _guard = match INDEX_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Ok(index_path) = index_file(app) else {
        return;
    };
    let entries = upsert(
        read_index_file(&index_path),
        entry_from_project(project, path, thumbnail),
        MAX_RECENTS,
    );
    let _ = write_index_file(&index_path, &entries);
}

/// Record a project that was just saved and always refresh its thumbnail.
pub fn record_saved(app: &AppHandle, project: &Project, path: &str) {
    record(app, project, path, None);
    spawn_thumbnail(app.clone(), project.clone(), path.to_string());
}

/// Record a project that was just saved/opened and refresh its thumbnail in
/// the background.
pub fn record_and_thumb(app: &AppHandle, project: &Project, path: &str) {
    let needs_thumb = {
        let _guard = match INDEX_LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Ok(index_path) = index_file(app) else {
            return;
        };
        let key = normalize(path);
        read_index_file(&index_path)
            .into_iter()
            .find(|entry| normalize(&entry.path) == key)
            .and_then(|entry| entry.thumbnail.clone())
            .is_none()
    };
    record(app, project, path, None);
    if needs_thumb {
        spawn_thumbnail(app.clone(), project.clone(), path.to_string());
    }
}

/// Render a thumbnail on a worker thread and store it in the index.
pub fn spawn_thumbnail(app: AppHandle, project: Project, path: String) {
    std::thread::spawn(move || {
        if let Some(data) = render_thumbnail(&project) {
            record(&app, &project, &path, Some(data));
        }
    });
}

fn render_thumbnail(project: &Project) -> Option<String> {
    let duration = project.composition.duration;
    let time = if duration.is_finite() && duration > 0.0 {
        (duration * 0.25).min(2.0)
    } else {
        0.0
    };
    openflow_gpu::compositor::render_comp_frame_scaled(project, None, time, Some(480)).ok()
}

/// The demo project created on first launch so the workbench is never empty.
fn demo_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app_data_dir(app)?.join("OPENFLOW Demo.ofproj"))
}

fn ensure_demo(app: &AppHandle) {
    let Ok(path) = demo_path(app) else {
        return;
    };
    if path.exists() {
        return;
    }
    let project = starter_project("OPENFLOW Demo", 1920, 1080, 30.0, 10.0);
    let Ok(json) = serde_json::to_string_pretty(&project) else {
        return;
    };
    if std::fs::write(&path, json).is_ok() {
        record(app, &project, &path.to_string_lossy(), None);
    }
}

/// List the workbench, refreshing names/metadata from the files on disk and
/// dropping entries whose project file no longer exists.
pub fn list(app: &AppHandle) -> Vec<RecentProject> {
    let Ok(index_path) = index_file(app) else {
        return Vec::new();
    };
    let mut entries = read_index_file(&index_path);
    // Seed the workbench only on a fresh install. Checking whether the index
    // file exists (rather than whether the parsed list is empty) keeps the demo
    // from coming back after the user removes the last entry.
    if !index_exists(app) {
        ensure_demo(app);
        entries = read_index_file(&index_path);
    }
    entries.retain(|entry| Path::new(&entry.path).exists());
    for entry in &mut entries {
        if let Ok(project) = read_project_file(&entry.path) {
            entry.name = project.name;
            entry.width = project.composition.width;
            entry.height = project.composition.height;
            entry.fps = project.composition.fps;
            entry.duration = project.composition.duration;
        }
    }
    entries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    entries.truncate(MAX_RECENTS);
    entries
}

/// Render (or return the cached) thumbnail for one workbench entry.
pub fn thumbnail(app: &AppHandle, path: &str) -> Result<String, String> {
    let key = normalize(path);
    let known = read_index_file(&index_file(app)?)
        .into_iter()
        .find(|entry| normalize(&entry.path) == key)
        .ok_or_else(|| "Project is not in the workbench".to_string())?;
    if let Some(data) = known.thumbnail {
        return Ok(data);
    }
    let project = read_project_file(path)?;
    let data = render_thumbnail(&project).ok_or_else(|| "Could not render thumbnail".to_string())?;
    record(app, &project, path, Some(data.clone()));
    Ok(data)
}

/// Rename a workbench project on disk and in the index.
pub fn rename(app: &AppHandle, path: &str, name: &str) -> Result<Vec<RecentProject>, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Project name cannot be empty".to_string());
    }
    let name: String = name.chars().take(80).collect();
    let key = normalize(path);

    {
        let _guard = match INDEX_LOCK.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let index_path = index_file(app)?;
        let mut entries = read_index_file(&index_path);
        let entry = entries
            .iter_mut()
            .find(|entry| normalize(&entry.path) == key)
            .ok_or_else(|| "Project is not in the workbench".to_string())?;

        // Update the project file too, keeping relative media paths untouched.
        let raw = std::fs::read_to_string(&entry.path).map_err(|e| e.to_string())?;
        let mut project: Project = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        project.name = name.clone();
        project.touch();
        let json = serde_json::to_string_pretty(&project).map_err(|e| e.to_string())?;
        std::fs::write(&entry.path, json).map_err(|e| e.to_string())?;

        entry.name = name;
        entry.updated_at = now_secs();
        let _ = write_index_file(&index_path, &entries);
    }

    Ok(list(app))
}

/// Remove one project from the index. The `.ofproj` file itself is left on
/// disk; this only forgets it on the workbench. Returns the remaining entries.
pub fn remove(app: &AppHandle, path: &str) -> Result<Vec<RecentProject>, String> {
    let _guard = match INDEX_LOCK.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let index_path = index_file(app)?;
    let entries = remove_entry(read_index_file(&index_path), path);
    write_index_file(&index_path, &entries)?;
    Ok(entries)
}

/// Recursively collect `.ofproj` files under `root`, newest-agnostic and
/// sorted for a stable result.
///
/// Hidden folders are skipped and the walk stops at three levels, which covers
/// the usual `Projects/<client>/<show>/edit.ofproj` layout without scanning an
/// entire drive when the wrong folder is picked. `limit` caps the work done for
/// a folder that turns out to hold hundreds of projects.
pub(crate) fn discover_ofproj(root: &Path, limit: usize) -> Vec<PathBuf> {
    const MAX_DEPTH: usize = 3;
    let mut found: Vec<PathBuf> = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if found.len() >= limit {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let hidden = entry
                .file_name()
                .to_string_lossy()
                .starts_with('.');
            if path.is_dir() {
                if !hidden && depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            let is_project = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ofproj"));
            if is_project {
                found.push(path);
                if found.len() >= limit {
                    break;
                }
            }
        }
    }
    found.sort();
    found
}

/// Add every project found under `folder` to the workbench. The `.ofproj`
/// files stay where they are; only the index changes. Returns the refreshed
/// list, like the other workbench mutations.
pub fn import_folder(app: &AppHandle, folder: &str) -> Result<Vec<RecentProject>, String> {
    let root = Path::new(folder);
    if !root.is_dir() {
        return Err("That is not a folder".to_string());
    }
    let found = discover_ofproj(root, MAX_RECENTS * 4);
    if found.is_empty() {
        return Err("No .ofproj files found in that folder".to_string());
    }
    let mut added = 0usize;
    for path in found {
        let text = path.to_string_lossy().to_string();
        // Unreadable or corrupt files are skipped rather than failing the whole
        // import: one bad project in a folder should not block the rest.
        if let Ok(project) = read_project_file(&text) {
            record(app, &project, &text, None);
            added += 1;
        }
    }
    if added == 0 {
        return Err("Could not read any project in that folder".to_string());
    }
    Ok(list(app))
}

/// Put a project back on the workbench by reading its file again. Used by the
/// undo affordance after "Remove from workbench".
pub fn restore(app: &AppHandle, path: &str) -> Result<Vec<RecentProject>, String> {
    if !Path::new(path).exists() {
        return Err("The project file no longer exists".to_string());
    }
    let project = read_project_file(path)?;
    record(app, &project, path, None);
    Ok(list(app))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Distinguishes temp dirs within one test process; tests run in parallel.
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    /// An entry whose `updated_at` is a fixed timestamp, so ordering tests do
    /// not depend on the clock.
    fn entry(path: &str, name: &str, updated_at: u64) -> RecentProject {
        RecentProject {
            path: path.to_string(),
            name: name.to_string(),
            width: 1920,
            height: 1080,
            fps: 30.0,
            duration: 10.0,
            updated_at,
            thumbnail: None,
        }
    }

    /// A temp dir unique to this test process, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "openflow-recent-tests-{}-{}",
                std::process::id(),
                NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
            );
            let dir = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            TempDir(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn normalize_lowercases_and_swaps_slashes() {
        assert_eq!(normalize(r"C:\Projects\Foo.ofproj"), r"c:\projects\foo.ofproj");
        assert_eq!(normalize("c:/Projects/Foo.ofproj"), r"c:\projects\foo.ofproj");
        assert_eq!(
            normalize("C:/PROJECTS/Foo.ofproj"),
            normalize(r"c:\projects\foo.ofproj")
        );
    }

    #[test]
    fn upsert_new_entry_goes_first() {
        let first = entry(r"C:\a\old.ofproj", "Old", 1);
        let entries = upsert(vec![first], entry(r"C:\b\new.ofproj", "New", 2), MAX_RECENTS);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "New");
        assert_eq!(entries[0].path, r"C:\b\new.ofproj");
        assert_eq!(entries[0].updated_at, 2);
        assert_eq!(entries[1].name, "Old");
    }

    #[test]
    fn upsert_existing_path_moves_to_front_and_updates_fields() {
        let existing = entry(r"C:\Projects\Demo.ofproj", "Old Name", 1);
        let entries = upsert(
            vec![existing],
            entry(r"c:/projects/demo.ofproj", "New Name", 99),
            MAX_RECENTS,
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "New Name");
        assert_eq!(entries[0].updated_at, 99);
        // The stored path comes from the new call, not the old entry.
        assert_eq!(entries[0].path, r"c:/projects/demo.ofproj");
    }

    #[test]
    fn upsert_preserves_existing_thumbnail_when_new_entry_has_none() {
        let existing = RecentProject {
            thumbnail: Some("data:image/png;base64,AAAA".to_string()),
            ..entry(r"C:\a\demo.ofproj", "Demo", 1)
        };
        let entries = upsert(vec![existing], entry(r"C:\a\demo.ofproj", "Demo", 2), MAX_RECENTS);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].thumbnail.as_deref(),
            Some("data:image/png;base64,AAAA")
        );
    }

    #[test]
    fn upsert_caps_at_max_recents_dropping_oldest() {
        let entries: Vec<RecentProject> = (0..MAX_RECENTS as u64)
            .map(|i| entry(&format!(r"C:\p\{i}.ofproj"), &format!("P{i}"), i))
            .collect();
        let entries = upsert(entries, entry(r"C:\p\fresh.ofproj", "Fresh", 999), MAX_RECENTS);
        assert_eq!(entries.len(), MAX_RECENTS);
        assert_eq!(entries[0].name, "Fresh");
        assert_eq!(entries[0].updated_at, 999);
        // The entry with the lowest `updated_at` (P0) was evicted.
        assert!(!entries.iter().any(|e| e.name == "P0"));
        assert!(entries.iter().any(|e| e.name == "P11"));
    }

    #[test]
    fn remove_entry_drops_matching_normalized_path() {
        let entries = vec![
            entry(r"C:\a\one.ofproj", "One", 3),
            entry(r"C:\b\two.ofproj", "Two", 2),
            entry(r"C:\c\three.ofproj", "Three", 1),
        ];
        let entries = remove_entry(entries, "c:/B/TWO.OFPROJ");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "One");
        assert_eq!(entries[1].name, "Three");
    }

    #[test]
    fn remove_entry_unknown_path_is_a_no_op() {
        let entries = vec![entry(r"C:\a\one.ofproj", "One", 3)];
        let entries = remove_entry(entries, r"C:\missing.ofproj");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "One");
    }

    #[test]
    fn index_round_trip_via_temp_file() {
        let temp = TempDir::new();
        let index_path = temp.path().join("recent-projects.json");
        let original = vec![
            RecentProject {
                path: r"C:\a\one.ofproj".to_string(),
                name: "One".to_string(),
                width: 1920,
                height: 1080,
                fps: 30.0,
                duration: 10.0,
                updated_at: 3,
                thumbnail: Some("data:image/png;base64,AAAA".to_string()),
            },
            RecentProject {
                path: r"C:\b\two.ofproj".to_string(),
                name: "Two".to_string(),
                width: 1280,
                height: 720,
                fps: 24.0,
                duration: 5.0,
                updated_at: 2,
                thumbnail: None,
            },
        ];
        write_index_file(&index_path, &original).expect("write index");
        let read_back = read_index_file(&index_path);
        assert_eq!(read_back.len(), 2);
        assert_eq!(read_back[0].path, r"C:\a\one.ofproj");
        assert_eq!(read_back[0].name, "One");
        assert_eq!(read_back[0].width, 1920);
        assert_eq!(read_back[0].updated_at, 3);
        assert_eq!(
            read_back[0].thumbnail.as_deref(),
            Some("data:image/png;base64,AAAA")
        );
        assert_eq!(read_back[1].name, "Two");
        assert_eq!(read_back[1].fps, 24.0);
        assert!(read_back[1].thumbnail.is_none());
    }

    #[test]
    fn read_index_file_missing_or_corrupt_returns_empty() {
        let temp = TempDir::new();
        let missing = temp.path().join("does-not-exist.json");
        assert!(read_index_file(&missing).is_empty());

        let corrupt = temp.path().join("corrupt.json");
        std::fs::write(&corrupt, "{not json").expect("write corrupt file");
        assert!(read_index_file(&corrupt).is_empty());
    }

    #[test]
    fn discover_finds_projects_in_subfolders_and_ignores_other_files() {
        let temp = TempDir::new();
        let flat = temp.path().join("flat.ofproj");
        std::fs::write(&flat, "{}").expect("write project");
        std::fs::write(temp.path().join("notes.txt"), "x").expect("write notes");
        let nested_dir = temp.path().join("client").join("show");
        std::fs::create_dir_all(&nested_dir).expect("create nested dir");
        let nested = nested_dir.join("edit.OFPROJ");
        std::fs::write(&nested, "{}").expect("write nested project");

        let found = discover_ofproj(temp.path(), 10);
        assert_eq!(found.len(), 2);
        assert!(found.iter().any(|path| path == &flat));
        assert!(found.iter().any(|path| path == &nested));
    }

    #[test]
    fn discover_skips_hidden_folders_and_honours_the_limit() {
        let temp = TempDir::new();
        let hidden = temp.path().join(".git");
        std::fs::create_dir_all(&hidden).expect("create hidden dir");
        std::fs::write(hidden.join("buried.ofproj"), "{}").expect("write buried project");
        for index in 0..5 {
            std::fs::write(temp.path().join(format!("p{index}.ofproj")), "{}")
                .expect("write project");
        }

        let all = discover_ofproj(temp.path(), 10);
        assert_eq!(all.len(), 5, "hidden folder should be skipped");
        assert!(all.iter().all(|path| !path.to_string_lossy().contains(".git")));

        assert_eq!(discover_ofproj(temp.path(), 3).len(), 3);
    }
}
