//! reference image import: drag & drop, Ctrl+I, clipboard and context menus.
//! workers hash, store originals under `images/`, cache 512px previews, upload pixels.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, futures::check_ready};
use bevy::window::{FileDragAndDrop, PrimaryWindow};
use bevy_egui::EguiContexts;

use crate::canvas::camera::View;
use crate::canvas::frames;
use crate::canvas::manipulate::{ZCounter, spawn_image_node_with_z};
use crate::canvas::node::{ImageData, NodeSnapshot, Pose, to_bevy_image};
use crate::canvas::undo::{NodeData, NodeRecord, UndoEntry, UndoStack};
use crate::clipboard::{PasteNode, PastedPlacement};
use crate::project::tabs::Tabs;

use super::oplog::{MergeState, SavedNode};
use super::store::ProjectStore;

/// preview longest edge, px; the cap in `persist` and `node` must match.
const PREVIEW_MAX: u32 = 512;
/// keep unreferenced media this long before deleting it
pub const MEDIA_RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_IN_FLIGHT: usize = 6;
/// per-batch import cap (safety valve).
const MAX_FOLDER_FILES: usize = 1000;
/// drop-grid spacing, world units.
const DROP_GRID_CELL: f32 = 520.0;

enum ImportSource {
    File(PathBuf),
    /// clipboard pixels: no source file, so encoded as PNG.
    Pixels {
        name: String,
        image: image::RgbaImage,
    },
    /// one node from an in-app copy.
    Node {
        saved: SavedNode,
        source_root: PathBuf,
        abs_src: Option<PathBuf>,
        placement: PastedPlacement,
    },
}

impl ImportSource {
    /// deterministic order within a batch.
    fn sort_key(&self) -> PathBuf {
        match self {
            ImportSource::File(path) => path.clone(),
            ImportSource::Pixels { name, .. } => PathBuf::from(name),
            ImportSource::Node { saved, abs_src, .. } => abs_src
                .clone()
                .or_else(|| saved.src.clone().map(PathBuf::from))
                .or_else(|| saved.label.clone().map(PathBuf::from))
                .unwrap_or_default(),
        }
    }
}

#[derive(Resource, Default)]
pub struct ImportQueue {
    pending: VecDeque<(usize, ImportSource)>,
    in_flight: Vec<Task<Incoming>>,
    batch_center: Vec2,
    batch_total: usize,
}

/// dev helper: import a folder from `--import <dir>`.
#[derive(Resource)]
pub struct StartupImport(pub PathBuf);

struct Incoming {
    index: usize,
    result: anyhow::Result<ImportedNode>,
}

enum ImportedNode {
    Image {
        image: ImportedImage,
        placement: Option<PastedPlacement>,
        orig_name: Option<String>,
    },
    Frame {
        label: String,
        pose: Pose,
        z: f32,
    },
}

struct ImportedImage {
    rel_path: String,
    abs_path: PathBuf,
    orig_name: String,
    hash: String,
    natural: UVec2,
    preview_size: UVec2,
    preview: Image,
}

impl ImportQueue {
    pub fn is_active(&self) -> bool {
        !self.pending.is_empty() || !self.in_flight.is_empty()
    }

    /// (done, total) for the current batch.
    pub fn progress(&self) -> Option<(usize, usize)> {
        if !self.is_active() || self.batch_total == 0 {
            return None;
        }
        let done = self
            .batch_total
            .saturating_sub(self.pending.len() + self.in_flight.len());
        Some((done.min(self.batch_total), self.batch_total))
    }
}

/// queue files or folders; multiple images land in a grid around `spawn_center`.
pub fn enqueue_paths(queue: &mut ImportQueue, spawn_center: Vec2, paths: Vec<PathBuf>) {
    let mut sources = Vec::new();
    for p in paths {
        if p.is_dir() {
            let mut files = Vec::new();
            collect_images(&p, 0, &mut files);
            sources.extend(files.into_iter().map(ImportSource::File));
        } else if is_supported_image(&p) {
            sources.push(ImportSource::File(p));
        }
    }
    enqueue_sources(queue, spawn_center, sources);
}

/// queue clipboard pixels as one import. the image lands at the cursor at its
/// default display size.
pub fn enqueue_clipboard_image(
    queue: &mut ImportQueue,
    spawn_center: Vec2,
    image: image::RgbaImage,
) {
    enqueue_sources(
        queue,
        spawn_center,
        vec![ImportSource::Pixels {
            name: "clipboard.png".to_string(),
            image,
        }],
    );
}

/// queue a rich clipboard selection. images are imported into this project,
/// frames spawn without touching the media store.
pub fn enqueue_clipboard_nodes(queue: &mut ImportQueue, spawn_center: Vec2, nodes: Vec<PasteNode>) {
    if nodes.is_empty() {
        return;
    }
    let sources = nodes
        .into_iter()
        .map(|node| ImportSource::Node {
            saved: node.saved,
            source_root: node.source_root,
            abs_src: node.abs_src,
            placement: node.placement,
        })
        .collect();
    enqueue_sources(queue, spawn_center, sources);
}

fn enqueue_sources(queue: &mut ImportQueue, spawn_center: Vec2, mut sources: Vec<ImportSource>) {
    if sources.is_empty() {
        return;
    }
    sources.sort_by_cached_key(|s| s.sort_key());
    sources.truncate(MAX_FOLDER_FILES);

    if !queue.is_active() {
        queue.batch_center = spawn_center;
        queue.batch_total = 0;
    }
    for source in sources {
        let idx = queue.batch_total;
        queue.batch_total += 1;
        queue.pending.push_back((idx, source));
    }
}

fn is_supported_image(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tga" | "tif" | "tiff"
            )
        })
        .unwrap_or(false)
}

fn collect_images(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= MAX_FOLDER_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')))
        .collect();
    items.sort();
    for p in items {
        if out.len() >= MAX_FOLDER_FILES {
            return;
        }
        if p.is_dir() {
            collect_images(&p, depth + 1, out);
        } else if is_supported_image(&p) {
            out.push(p);
        }
    }
}

// systems

pub fn handle_dropped_files(
    mut messages: MessageReader<FileDragAndDrop>,
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Camera, &GlobalTransform)>,
    view: Res<View>,
    mut queue: ResMut<ImportQueue>,
    tabs: Res<Tabs>,
) {
    if tabs.active_read_only() {
        for _ in messages.read() {}
        return;
    }
    let mut paths = Vec::new();
    for msg in messages.read() {
        if let FileDragAndDrop::DroppedFile { path_buf, .. } = msg {
            paths.push(path_buf.clone());
        }
    }
    if paths.is_empty() {
        return;
    }
    let (camera, cam_tf) = *camera;
    let spawn_center = window
        .cursor_position()
        .and_then(|c| camera.viewport_to_world_2d(cam_tf, c).ok())
        .unwrap_or_else(|| view.center.as_vec2());
    enqueue_paths(&mut queue, spawn_center, paths);
}

pub fn startup_import(
    startup: Option<Res<StartupImport>>,
    mut queue: ResMut<ImportQueue>,
    mut commands: Commands,
    tabs: Res<Tabs>,
) {
    let Some(startup) = startup else {
        return;
    };
    if tabs.active_read_only() {
        commands.remove_resource::<StartupImport>();
        return;
    }
    info!("startup import: {}", startup.0.display());
    enqueue_paths(&mut queue, Vec2::ZERO, vec![startup.0.clone()]);
    commands.remove_resource::<StartupImport>();
}

/// Ctrl+I: pick files with the native dialog.
pub fn dialog_import(
    keys: Res<ButtonInput<KeyCode>>,
    view: Res<View>,
    mut queue: ResMut<ImportQueue>,
    mut dialogs: NonSendMut<crate::dialogs::Dialogs>,
    mut dialog_results: ResMut<crate::dialogs::DialogResults>,
    mut contexts: EguiContexts,
    chord_mem: Res<crate::canvas::ChordMemory>,
    chord_frame: Res<crate::canvas::lod::FrameCounter>,
    tabs: Res<Tabs>,
) {
    if tabs.active_read_only() {
        dialog_results.files.clear();
        return;
    }
    // finished pickers are collected first; the dialog itself never blocks.
    if !dialog_results.files.is_empty() {
        let paths = std::mem::take(&mut dialog_results.files);
        enqueue_paths(&mut queue, view.center.as_vec2(), paths);
    }

    let ctrl = crate::canvas::command_down(&keys, &chord_mem, chord_frame.0);
    if !(ctrl && keys.just_pressed(KeyCode::KeyI)) {
        return;
    }
    let egui_busy = crate::canvas::egui_keyboard_busy(&mut contexts);
    if egui_busy {
        return;
    }
    dialogs.pick_images();
}

pub fn pump_import_queue(
    mut queue: ResMut<ImportQueue>,
    store: Res<ProjectStore>,
    tabs: Res<Tabs>,
) {
    if tabs.active_read_only() {
        return;
    }
    while queue.in_flight.len() < MAX_IN_FLIGHT {
        let Some((index, source)) = queue.pending.pop_front() else {
            break;
        };
        let store = store.clone();
        let task = AsyncComputeTaskPool::get().spawn(async move {
            let result = import_one(&store, source);
            Incoming { index, result }
        });
        queue.in_flight.push(task);
    }
}

pub fn collect_imports(
    mut queue: ResMut<ImportQueue>,
    mut commands: Commands,
    mut images: ResMut<Assets<Image>>,
    mut zc: ResMut<ZCounter>,
    mut undo: ResMut<UndoStack>,
    tabs: Res<Tabs>,
) {
    if tabs.active_read_only() {
        queue.pending.clear();
        queue.in_flight.clear();
        return;
    }
    let mut done: Vec<Incoming> = Vec::new();
    let mut i = 0;
    while i < queue.in_flight.len() {
        if let Some(result) = check_ready(&mut queue.in_flight[i]) {
            let _ = queue.in_flight.swap_remove(i);
            done.push(result);
        } else {
            i += 1;
        }
    }
    if done.is_empty() {
        return;
    }
    done.sort_by_key(|d| d.index);

    let tab_id = tabs.active_id().unwrap_or(0);
    let total = queue.batch_total.max(1);
    let mut imported_records: Vec<NodeRecord> = Vec::new();
    for incoming in done {
        let index = incoming.index;
        match incoming.result {
            Ok(ImportedNode::Frame { label, pose, z }) => {
                zc.0 = zc.0.max(z);
                let entity =
                    frames::spawn_frame(&mut commands, tab_id, true, None, label.clone(), pose, z);
                imported_records.push(NodeRecord {
                    entity,
                    tab_id,
                    data: NodeData::Frame { label },
                    snap: NodeSnapshot {
                        pose,
                        z,
                        flip_x: false,
                        flip_y: false,
                        crop: Rect::from_corners(Vec2::ZERO, Vec2::ONE),
                        px_scale: 1.0,
                    },
                });
            }
            Ok(ImportedNode::Image {
                image: imported,
                placement,
                orig_name,
            }) => {
                // rich pastes keep their crop, plain clipboard images are whole.
                let natural = imported.natural;
                let (crop, px_scale, pose, z, flip_x, flip_y) = match placement {
                    Some(PastedPlacement {
                        pose,
                        z,
                        crop,
                        px_scale,
                        flip_x,
                        flip_y,
                    }) => {
                        let crop = clamp_crop(crop, natural);
                        let px_scale = px_scale.max(1e-4);
                        (
                            crop,
                            px_scale,
                            Pose {
                                size: crop.size() * px_scale,
                                ..pose
                            },
                            z,
                            flip_x,
                            flip_y,
                        )
                    }
                    None => {
                        let crop = ImageData::full_crop(natural);
                        let px_scale = ImageData::default_px_scale(natural);
                        (
                            crop,
                            px_scale,
                            Pose {
                                center: queue.batch_center + grid_cell_offset(index, total),
                                size: crop.size() * px_scale,
                                rot: 0.0,
                            },
                            zc.next(),
                            false,
                            false,
                        )
                    }
                };
                zc.0 = zc.0.max(z);
                let data = ImageData {
                    rel_path: imported.rel_path,
                    abs_path: imported.abs_path,
                    orig_name: orig_name
                        .filter(|name| !name.is_empty())
                        .unwrap_or(imported.orig_name),
                    hash: imported.hash,
                    natural,
                    preview: images.add(imported.preview),
                    preview_size: imported.preview_size,
                    preview_pending: false, // the preview arrives with the node
                    crop,
                    px_scale,
                };
                let data_for_record = data.clone();
                let entity = spawn_image_node_with_z(
                    &mut commands,
                    data,
                    pose,
                    tab_id,
                    true,
                    z,
                    flip_x,
                    flip_y,
                );
                imported_records.push(NodeRecord {
                    entity,
                    tab_id,
                    data: NodeData::Image(data_for_record),
                    snap: NodeSnapshot {
                        pose,
                        z,
                        flip_x,
                        flip_y,
                        crop,
                        px_scale,
                    },
                });
            }
            Err(err) => warn!("import failed: {err:#}"),
        }
    }
    if !imported_records.is_empty() {
        undo.push(UndoEntry::Added {
            items: imported_records,
        });
    }
}

fn clamp_crop(crop: Rect, natural: UVec2) -> Rect {
    let full = ImageData::full_crop(natural);
    let min = crop.min.clamp(full.min, full.max);
    let max = crop.max.clamp(full.min, full.max);
    if max.x <= min.x || max.y <= min.y {
        full
    } else {
        Rect::from_corners(min, max)
    }
}

fn grid_cell_offset(index: usize, total: usize) -> Vec2 {
    if total <= 1 {
        return Vec2::ZERO;
    }
    let cols = (total as f32).sqrt().ceil() as usize;
    let rows = total.div_ceil(cols);
    let col = index % cols;
    let row = index / cols;
    Vec2::new(
        (col as f32 - (cols as f32 - 1.0) * 0.5) * DROP_GRID_CELL,
        -((row as f32) - (rows as f32 - 1.0) * 0.5) * DROP_GRID_CELL,
    )
}

// worker

fn import_one(store: &ProjectStore, source: ImportSource) -> anyhow::Result<ImportedNode> {
    match source {
        ImportSource::File(path) => Ok(ImportedNode::Image {
            image: import_path(store, &path)?,
            placement: None,
            orig_name: None,
        }),
        ImportSource::Pixels { name, image } => {
            let bytes = encode_png(&image)?;
            Ok(ImportedNode::Image {
                image: import_bytes(store, bytes, "png".to_string(), name)?,
                placement: None,
                orig_name: None,
            })
        }
        ImportSource::Node {
            saved,
            source_root,
            abs_src,
            placement,
        } => {
            if saved.kind == "frame" {
                return Ok(ImportedNode::Frame {
                    label: saved.label.unwrap_or_else(|| "Frame".to_string()),
                    pose: placement.pose,
                    z: placement.z,
                });
            }
            anyhow::ensure!(saved.kind == "image", "unsupported node kind");
            let Some(path) = resolve_source(store, &saved, &source_root, abs_src.as_deref()) else {
                anyhow::bail!(
                    "source image missing for {}",
                    saved
                        .orig_name
                        .as_deref()
                        .or(saved.src.as_deref())
                        .unwrap_or("clipboard node")
                );
            };
            Ok(ImportedNode::Image {
                image: import_path(store, &path)?,
                placement: Some(placement),
                orig_name: saved.orig_name,
            })
        }
    }
}

/// try the copied absolute path, then the source project, then a blob already
/// present in this project.
fn resolve_source(
    store: &ProjectStore,
    saved: &SavedNode,
    source_root: &Path,
    abs_src: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = abs_src
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }
    if let Some(src) = &saved.src
        && !src.is_empty()
    {
        let path = source_root.join(src);
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(hash) = &saved.hash
        && !hash.is_empty()
    {
        let short = hash.get(..16).unwrap_or(hash);
        for ext in [
            "png", "jpg", "jpeg", "webp", "bmp", "gif", "tga", "tif", "tiff",
        ] {
            let path = store.images_dir().join(format!("{short}.{ext}"));
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

fn import_path(store: &ProjectStore, path: &Path) -> anyhow::Result<ImportedImage> {
    let bytes = std::fs::read(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "png".to_string());
    let orig_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string());
    import_bytes(store, bytes, ext, orig_name)
}

fn import_bytes(
    store: &ProjectStore,
    bytes: Vec<u8>,
    ext: String,
    orig_name: String,
) -> anyhow::Result<ImportedImage> {
    let dyn_img = image::load_from_memory(&bytes)?;
    let natural = UVec2::new(dyn_img.width().max(1), dyn_img.height().max(1));

    let hash = blake3::hash(&bytes).to_hex().to_string();
    let short = hash[..16].to_string();
    let rel_path = format!("images/{short}.{ext}");

    let dest = store.root.join(&rel_path);
    // content-addressed: a same-length file is already the blob. a short one is
    // an interrupted or partial write, so repair it.
    let needs_write = match std::fs::metadata(&dest) {
        Ok(meta) => meta.len() != bytes.len() as u64,
        Err(_) => true,
    };
    if needs_write {
        std::fs::write(&dest, &bytes)?;
    }

    let preview_img = dyn_img.resize(
        PREVIEW_MAX,
        PREVIEW_MAX,
        image::imageops::FilterType::CatmullRom,
    );
    let preview_size = UVec2::new(preview_img.width().max(1), preview_img.height().max(1));
    write_preview_cache(&store.cache_dir(), &short, &preview_img);

    Ok(ImportedImage {
        rel_path,
        abs_path: dest,
        orig_name,
        hash: short,
        natural,
        preview_size,
        preview: to_bevy_image(preview_img),
    })
}

fn encode_png(image: &image::RgbaImage) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder as _;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes).write_image(
        image.as_raw(),
        image.width(),
        image.height(),
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(bytes)
}

/// write a preview as PNG when it has alpha, JPEG otherwise.
pub fn write_preview_cache(dir: &std::path::Path, short: &str, img: &image::DynamicImage) {
    let _ = std::fs::create_dir_all(dir);
    if img.color().has_alpha() {
        let _ = img.save_with_format(dir.join(format!("{short}_512.png")), image::ImageFormat::Png);
    } else {
        let path = dir.join(format!("{short}_512.jpg"));
        if let Ok(file) = std::fs::File::create(path) {
            let mut writer = std::io::BufWriter::new(file);
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 85);
            let _ = encoder.encode_image(img);
        }
    }
}

pub fn read_preview_cache(dir: &std::path::Path, short: &str) -> Option<image::DynamicImage> {
    for ext in ["png", "jpg"] {
        let path = dir.join(format!("{short}_512.{ext}"));
        if path.exists() {
            match image::open(&path) {
                Ok(img) => return Some(img),
                // present but unreadable (partial copy): regeneration still works.
                Err(err) => warn!("preview cache unreadable ({}): {err}", path.display()),
            }
        }
    }
    None
}

/// remove image and preview files no visible node references
pub fn sweep_orphaned_media(
    store: &ProjectStore,
    merge: &MergeState,
    retention: Duration,
) -> usize {
    if merge.nodes.is_empty() {
        return 0;
    }
    if merge.read_only {
        return 0;
    }
    let mut images = HashSet::new();
    let mut hashes = HashSet::new();
    for (_, node) in merge.visible_nodes() {
        if node.kind != "image" {
            continue;
        }
        if let Some(src) = &node.src
            && let Some(name) = Path::new(src).file_name().and_then(|n| n.to_str())
        {
            images.insert(name.to_string());
            if let Some(stem) = Path::new(name).file_stem().and_then(|s| s.to_str()) {
                hashes.insert(stem.to_string());
            }
        }
        if let Some(hash) = &node.hash
            && !hash.is_empty()
        {
            hashes.insert(hash.clone());
        }
    }

    let now = SystemTime::now();
    let mut removed = sweep_files(&store.images_dir(), now, retention, |name| {
        images.contains(name)
    });
    removed += sweep_files(&store.cache_dir(), now, retention, |name| {
        preview_hash(name).is_none_or(|hash| hashes.contains(hash))
    });
    removed
}

fn sweep_files(
    dir: &Path,
    now: SystemTime,
    retention: Duration,
    keep: impl Fn(&str) -> bool,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.contains(".sync-conflict-") {
            continue;
        }
        if keep(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(mtime) = meta.modified().ok() else {
            continue;
        };
        let old = now
            .duration_since(mtime)
            .map(|age| age >= retention)
            .unwrap_or(false);
        if old && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn preview_hash(name: &str) -> Option<&str> {
    let stem = name
        .strip_suffix(".png")
        .or_else(|| name.strip_suffix(".jpg"))?;
    stem.strip_suffix("_512")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::oplog::{Rev, SavedNode};
    use uuid::Uuid;

    fn image_node(src: &str, hash: &str) -> SavedNode {
        SavedNode {
            kind: "image".to_string(),
            src: Some(src.to_string()),
            hash: Some(hash.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn orphaned_media_is_swept_after_retention() {
        let root = std::env::temp_dir().join(format!(
            "refcanvas-media-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let store = ProjectStore { root: root.clone() };
        store.ensure_dirs().unwrap();
        let mut merge = MergeState::default();
        merge.merge(
            Uuid::now_v7(),
            Rev {
                w: 1,
                c: 0,
                d: "dev".to_string(),
                n: 0,
            },
            false,
            Some(image_node("images/used.png", "used")),
        );
        merge.merge(
            Uuid::now_v7(),
            Rev {
                w: 1,
                c: 1,
                d: "dev".to_string(),
                n: 0,
            },
            false,
            Some(image_node("images/missing.png", "missing")),
        );

        for path in [
            store.images_dir().join("used.png"),
            store.images_dir().join("orphan.png"),
            store.cache_dir().join("used_512.png"),
            store.cache_dir().join("missing_512.png"),
            store.cache_dir().join("orphan_512.jpg"),
            store.cache_dir().join("legacy.cache"),
            store.cache_dir().join(".hidden"),
            store
                .cache_dir()
                .join("orphan_512.jpg.sync-conflict-20260101-000000-ABCDEFG"),
        ] {
            std::fs::write(path, b"x").unwrap();
        }

        assert_eq!(
            sweep_orphaned_media(&store, &merge, Duration::from_secs(3600)),
            0
        );
        assert!(store.images_dir().join("orphan.png").exists());
        assert!(store.cache_dir().join("orphan_512.jpg").exists());

        assert_eq!(sweep_orphaned_media(&store, &merge, Duration::ZERO), 2);
        assert!(store.images_dir().join("used.png").exists());
        assert!(!store.images_dir().join("orphan.png").exists());
        assert!(store.cache_dir().join("used_512.png").exists());
        assert!(store.cache_dir().join("missing_512.png").exists());
        assert!(!store.cache_dir().join("orphan_512.jpg").exists());
        assert!(store.cache_dir().join("legacy.cache").exists());
        assert!(store.cache_dir().join(".hidden").exists());
        assert!(
            store
                .cache_dir()
                .join("orphan_512.jpg.sync-conflict-20260101-000000-ABCDEFG")
                .exists()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rich_source_falls_back_to_a_target_hash_blob() {
        let root = std::env::temp_dir().join(format!(
            "refcanvas-rich-source-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let store = ProjectStore { root: root.clone() };
        store.ensure_dirs().unwrap();
        let blob = store.images_dir().join("abcd.png");
        std::fs::write(&blob, b"x").unwrap();
        let saved = SavedNode {
            kind: "image".to_string(),
            src: Some("images/missing.png".to_string()),
            hash: Some("abcd".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_source(&store, &saved, Path::new("/does/not/exist"), None),
            Some(blob)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn crop_is_clamped_to_the_imported_natural_size() {
        let crop = Rect::from_corners(Vec2::new(-10.0, -5.0), Vec2::new(500.0, 60.0));
        assert_eq!(
            clamp_crop(crop, UVec2::new(100, 50)),
            Rect::from_corners(Vec2::ZERO, Vec2::new(100.0, 50.0))
        );
        let empty = Rect::from_corners(Vec2::new(40.0, 40.0), Vec2::new(40.0, 45.0));
        assert_eq!(
            clamp_crop(empty, UVec2::new(100, 50)),
            ImageData::full_crop(UVec2::new(100, 50))
        );
    }

    #[test]
    fn read_only_projects_pause_media_sweep() {
        let root = std::env::temp_dir().join(format!(
            "refcanvas-media-readonly-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let store = ProjectStore { root: root.clone() };
        store.ensure_dirs().unwrap();
        std::fs::write(store.images_dir().join("orphan.png"), b"x").unwrap();
        let mut merge = MergeState {
            read_only: true,
            read_only_v: 2,
            ..Default::default()
        };
        merge.merge(
            Uuid::now_v7(),
            Rev {
                w: 1,
                c: 0,
                d: "dev".to_string(),
                n: 0,
            },
            false,
            Some(image_node("images/used.png", "used")),
        );
        assert_eq!(sweep_orphaned_media(&store, &merge, Duration::ZERO), 0);
        assert!(store.images_dir().join("orphan.png").exists());
        let _ = std::fs::remove_dir_all(root);
    }
}
