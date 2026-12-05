//! system clipboard: one original image on the system clipboard, plus an
//! in-memory copy of the whole selection so refcanvas can paste all nodes back.
//! slow work runs on workers.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use bevy::prelude::*;
use bevy::tasks::{AsyncComputeTaskPool, Task, futures::check_ready};
use bevy::window::PrimaryWindow;

use crate::canvas::camera::View;
use crate::canvas::hit;
use crate::canvas::manipulate::{self, ZCounter};
use crate::canvas::node::Pose;
use crate::canvas::selection::{NodeQ, Selection};
use crate::project::import::{self, ImportQueue};
use crate::project::oplog::SavedNode;
use crate::project::persist;

/// how many in-app copies stay available for paste.
const COPY_HISTORY: usize = 16;
/// coarse sample side; exact hashes don't survive a clipboard round-trip
/// (macos re-encodes through tiff, for one).
const FINGERPRINT_SIDE: u32 = 12;
/// mean per-channel difference still accepted as the same image.
const FINGERPRINT_TOLERANCE: u32 = 10;
/// gap kept between a pasted group and the viewport edge, logical px
const PASTE_MARGIN_PX: f32 = 16.0;

/// one node in an in-app copy.
#[derive(Clone, Debug)]
pub struct ClipNode {
    pub saved: SavedNode,
    pub abs_src: Option<PathBuf>,
}

/// whole selection kept in memory and matched by the clipboard image.
#[derive(Clone, Debug)]
pub struct ClipboardSelection {
    pub source_root: PathBuf,
    pub nodes: Vec<ClipNode>,
}

/// exact target placement for a rich paste.
#[derive(Clone, Copy, Debug)]
pub struct PastedPlacement {
    pub pose: Pose,
    pub z: f32,
    pub crop: Rect,
    pub px_scale: f32,
    pub flip_x: bool,
    pub flip_y: bool,
}

/// one node ready for the import queue.
#[derive(Clone, Debug)]
pub struct PasteNode {
    pub saved: SavedNode,
    pub source_root: PathBuf,
    pub abs_src: Option<PathBuf>,
    pub placement: PastedPlacement,
}

/// a copy prepared on the main thread.
pub struct CopyBatch {
    pub selection: ClipboardSelection,
    /// source files for the single system clipboard image, topmost first.
    pub images: Vec<PathBuf>,
}

pub struct ClipboardPlugin;

impl Plugin for ClipboardPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SystemClipboard>()
            .add_systems(Update, (poll_copy, poll_paste).chain());
    }
}

#[derive(Resource, Default)]
pub struct SystemClipboard {
    /// long-lived handle; x11 only serves the selection while one exists.
    conn: Option<arboard::Clipboard>,
    /// in-flight ctrl+c image copy.
    copy: Option<Task<Option<(Fingerprint, ClipboardSelection)>>>,
    /// in-flight ctrl+v read.
    paste: Option<Task<PastePayload>>,
    /// world point captured at the keypress, so a slow read doesn't move it.
    paste_at: Vec2,
    /// node count while a copy worker runs, for the hud.
    copying: Option<usize>,
    /// recent in-app selections, newest first.
    history: VecDeque<(Fingerprint, ClipboardSelection)>,
}

impl SystemClipboard {
    /// true while a worker runs; the idle loop must keep ticking to collect it.
    pub fn is_active(&self) -> bool {
        self.copy.is_some() || self.paste.is_some()
    }

    /// node count while copying, for the hud.
    pub fn copy_progress(&self) -> Option<usize> {
        self.copying
    }

    /// open once and reuse the persistent handle.
    fn connection(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.conn.is_none() {
            match arboard::Clipboard::new() {
                Ok(cb) => self.conn = Some(cb),
                Err(err) => warn!("clipboard: cannot open the system clipboard: {err}"),
            }
        }
        self.conn.as_mut()
    }
}

/// what a clipboard read found, in paste-priority order.
enum PastePayload {
    Files(Vec<PathBuf>),
    Image(image::RgbaImage),
    Empty,
}

/// collect selected nodes, plus images inside selected frames, and pick the
/// source images to try for the one system clipboard image.
pub fn gather(selection: &Selection, q: &NodeQ, source_root: &Path) -> CopyBatch {
    let mut entities = selection.nodes.clone();
    let frames: Vec<Pose> = selection
        .nodes
        .iter()
        .filter_map(|entity| {
            let (_, tf, _, node) = q.get(*entity).ok()?;
            node.kind
                .is_frame()
                .then(|| manipulate::current_pose(tf, node))
        })
        .collect();
    for entity in crate::canvas::frames::contained_images(&frames, q) {
        if !entities.contains(&entity) {
            entities.push(entity);
        }
    }
    entities.sort_by(|a, b| {
        let za = q.get(*a).map(|(_, tf, ..)| tf.translation.z).unwrap_or(0.0);
        let zb = q.get(*b).map(|(_, tf, ..)| tf.translation.z).unwrap_or(0.0);
        za.total_cmp(&zb).then_with(|| a.cmp(b))
    });

    let mut nodes = Vec::with_capacity(entities.len());
    let mut images = Vec::new();
    for entity in entities {
        let Ok((_, tf, sprite, node)) = q.get(entity) else {
            continue;
        };
        let saved = persist::saved_from(tf, node, sprite);
        let abs_src = node
            .image()
            .map(|img| img.data.abs_path.to_string_lossy().into_owned());
        if let Some(img) = node.image()
            && !images.contains(&img.data.abs_path)
        {
            // entities are sorted bottom to top, so reversing later puts the
            // topmost image first.
            images.push(img.data.abs_path.clone());
        }
        nodes.push(ClipNode {
            saved,
            abs_src: abs_src.map(PathBuf::from),
        });
    }
    images.reverse();

    CopyBatch {
        selection: ClipboardSelection {
            source_root: source_root.to_path_buf(),
            nodes,
        },
        images,
    }
}

/// ctrl+c: put one unaltered original image on the system clipboard and keep
/// the full selection in memory for in-app paste.
pub fn copy_selection(sc: &mut SystemClipboard, batch: CopyBatch) {
    sc.connection();
    if batch.selection.nodes.is_empty() || sc.copy.is_some() {
        return;
    }
    if batch.images.is_empty() {
        info!("clipboard: nothing to copy, select an image or a frame with images");
        return;
    }
    let node_count = batch.selection.nodes.len();
    sc.copying = Some(node_count);
    let task = AsyncComputeTaskPool::get().spawn(async move {
        let mut selection = Some(batch.selection);
        for path in batch.images {
            let image = match image::open(&path) {
                Ok(image) => image.into_rgba8(),
                Err(err) => {
                    warn!("clipboard: cannot read {}: {err}", path.display());
                    continue;
                }
            };
            let fingerprint = Fingerprint::of(&image);
            if !set_arboard_image(image) {
                break;
            }
            info!("clipboard: copied {node_count} node(s)");
            return selection.take().map(|selection| (fingerprint, selection));
        }
        warn!("clipboard: no image could be copied");
        None
    });
    sc.copy = Some(task);
}

/// tiny sampled copy of the image, robust to platform re-encoding.
#[derive(Clone, Debug)]
struct Fingerprint {
    size: [u32; 2],
    samples: Vec<u8>,
}

impl Fingerprint {
    fn of(image: &image::RgbaImage) -> Self {
        let (w, h) = image.dimensions();
        let side = FINGERPRINT_SIDE;
        let mut samples = Vec::with_capacity((side * side * 4) as usize);
        for gy in 0..side {
            for gx in 0..side {
                let x = (gx * (w.saturating_sub(1))) / side.saturating_sub(1).max(1);
                let y = (gy * (h.saturating_sub(1))) / side.saturating_sub(1).max(1);
                samples.extend_from_slice(&image.get_pixel(x, y).0);
            }
        }
        Self {
            size: [w, h],
            samples,
        }
    }

    /// same dimensions and a very similar picture; samples survive re-encoding
    /// without matching a completely different image.
    fn matches(&self, other: &Self) -> bool {
        if self.size != other.size || self.samples.len() != other.samples.len() {
            return false;
        }
        let total: u32 = self
            .samples
            .iter()
            .zip(&other.samples)
            .map(|(a, b)| a.abs_diff(*b) as u32)
            .sum();
        let mean = total / self.samples.len().max(1) as u32;
        mean <= FINGERPRINT_TOLERANCE
    }
}

/// ctrl+v: read the clipboard on a worker; poll_paste imports it at `at`.
pub fn request_paste(sc: &mut SystemClipboard, at: Vec2) {
    sc.connection();
    if sc.paste.is_some() {
        return; // one read at a time; the keypress still counts as handled
    }
    sc.paste_at = at;
    let task = AsyncComputeTaskPool::get().spawn(async move { read_clipboard() });
    sc.paste = Some(task);
}

fn poll_copy(mut sc: ResMut<SystemClipboard>) {
    let finished = sc.copy.as_mut().and_then(check_ready);
    let Some(entry) = finished else {
        return;
    };
    sc.copy = None;
    sc.copying = None;
    let Some((fingerprint, selection)) = entry else {
        return;
    };
    sc.history
        .retain(|(known, _)| !known.matches(&fingerprint));
    sc.history.push_front((fingerprint, selection));
    sc.history.truncate(COPY_HISTORY);
}

fn poll_paste(
    mut sc: ResMut<SystemClipboard>,
    mut queue: ResMut<ImportQueue>,
    tabs: Res<crate::project::tabs::Tabs>,
    mut zc: ResMut<ZCounter>,
    view: Res<View>,
    window: Single<&Window, With<PrimaryWindow>>,
) {
    if tabs.active_read_only() {
        sc.paste = None;
        return;
    }
    let payload = {
        let Some(task) = sc.paste.as_mut() else {
            return;
        };
        check_ready(task)
    };
    let Some(payload) = payload else {
        return;
    };
    sc.paste = None;
    let at = sc.paste_at;
    match payload {
        PastePayload::Files(paths) => {
            info!("clipboard: pasted {} file(s)", paths.len());
            import::enqueue_paths(&mut queue, at, paths);
        }
        PastePayload::Image(image) => {
            let fingerprint = Fingerprint::of(&image);
            let selection = sc
                .history
                .iter()
                .find(|(known, _)| known.matches(&fingerprint))
                .map(|(_, selection)| selection.clone());
            if let Some(selection) = selection {
                let viewport = paste_viewport(&view, &window);
                let plan = plan_paste(selection, at, viewport, &mut zc);
                if plan.is_empty() {
                    info!("clipboard: selection has no usable nodes");
                    import::enqueue_clipboard_image(&mut queue, at, image);
                } else {
                    info!("clipboard: pasted {} node(s)", plan.len());
                    import::enqueue_clipboard_nodes(&mut queue, at, plan);
                }
            } else {
                info!(
                    "clipboard: pasted image ({}x{})",
                    image.width(),
                    image.height()
                );
                import::enqueue_clipboard_image(&mut queue, at, image);
            }
        }
        PastePayload::Empty => {
            info!("clipboard: nothing to paste, copy an image or files first");
        }
    }
}

/// current visible world rect, inset by a small screen-space margin.
fn paste_viewport(view: &View, window: &Window) -> Option<Rect> {
    let size = window.size();
    if size.x <= 1.0 || size.y <= 1.0 {
        return None;
    }
    let wpp = view.scale() as f32;
    let rect = Rect::from_center_size(view.center.as_vec2(), size * wpp);
    let margin = Vec2::splat(PASTE_MARGIN_PX * wpp);
    let min = rect.min + margin;
    let max = rect.max - margin;
    (max.x > min.x && max.y > min.y).then(|| Rect::from_corners(min, max))
}

/// translate the copied group so its centre lands on `at`, then keep it inside
/// the viewport. groups larger than the viewport are centred on that axis.
pub fn plan_paste(
    selection: ClipboardSelection,
    at: Vec2,
    viewport: Option<Rect>,
    zc: &mut ZCounter,
) -> Vec<PasteNode> {
    struct Planned {
        node: ClipNode,
        pose: Pose,
        crop: Rect,
        px_scale: f32,
    }

    let source_root = selection.source_root;
    let mut planned = Vec::with_capacity(selection.nodes.len());
    for node in selection.nodes {
        let saved = persist::normalize_saved(node.saved);
        let (pose, crop, px_scale) = match saved.kind.as_str() {
            "frame" => (
                Pose {
                    center: Vec2::new(saved.x, saved.y),
                    size: Vec2::new(saved.w, saved.h),
                    rot: saved.rot,
                },
                Rect::from_corners(Vec2::ZERO, Vec2::ONE),
                1.0,
            ),
            "image" => {
                let (_, crop, px_scale) = persist::saved_image_parts(&saved);
                (
                    Pose {
                        center: Vec2::new(saved.x, saved.y),
                        size: crop.size() * px_scale,
                        rot: saved.rot,
                    },
                    crop,
                    px_scale,
                )
            }
            _ => continue,
        };
        planned.push(Planned {
            node: ClipNode {
                saved,
                abs_src: node.abs_src,
            },
            pose,
            crop,
            px_scale,
        });
    }
    if planned.is_empty() {
        return Vec::new();
    }

    let bounds = planned
        .iter()
        .map(|node| hit::aabb_of(&node.pose))
        .reduce(|a, b| a.union(b))
        .unwrap_or(Rect::from_center_size(at, Vec2::ZERO));
    let delta = fit_translation(bounds, at, viewport);
    for node in &mut planned {
        node.pose.center += delta;
        node.node.saved.x = node.pose.center.x;
        node.node.saved.y = node.pose.center.y;
    }

    // preserve stacking order but drop gaps: source boards may have z values
    // spread far apart, and keeping those offsets pushes pastes outside the
    // camera depth range.
    let mut order: Vec<usize> = (0..planned.len()).collect();
    order.sort_by(|a, b| {
        planned[*a]
            .node
            .saved
            .z
            .total_cmp(&planned[*b].node.saved.z)
            .then_with(|| a.cmp(b))
    });
    let base = zc.next();
    for (rank, index) in order.into_iter().enumerate() {
        let z = base + rank as f32;
        planned[index].node.saved.z = z;
        zc.0 = zc.0.max(z);
    }

    planned
        .into_iter()
        .map(|node| PasteNode {
            placement: PastedPlacement {
                pose: node.pose,
                z: node.node.saved.z,
                crop: node.crop,
                px_scale: node.px_scale,
                flip_x: node.node.saved.flip_x,
                flip_y: node.node.saved.flip_y,
            },
            abs_src: node.node.abs_src,
            source_root: source_root.clone(),
            saved: node.node.saved,
        })
        .collect()
}

fn fit_translation(bounds: Rect, at: Vec2, viewport: Option<Rect>) -> Vec2 {
    let mut delta = at - bounds.center();
    let Some(view) = viewport else {
        return delta;
    };
    let min = bounds.min + delta;
    let max = bounds.max + delta;
    delta.x += axis_shift(min.x, max.x, view.min.x, view.max.x);
    delta.y += axis_shift(min.y, max.y, view.min.y, view.max.y);
    delta
}

/// shift needed to keep `min..max` inside `lo..hi`; oversized ranges centre.
fn axis_shift(min: f32, max: f32, lo: f32, hi: f32) -> f32 {
    if hi <= lo {
        return (lo + hi) * 0.5 - (min + max) * 0.5;
    }
    if max - min <= hi - lo {
        if min < lo {
            lo - min
        } else if max > hi {
            hi - max
        } else {
            0.0
        }
    } else {
        (lo + hi) * 0.5 - (min + max) * 0.5
    }
}

/// put one rgba image on the clipboard. returns false when the backend fails.
fn set_arboard_image(img: image::RgbaImage) -> bool {
    use std::borrow::Cow;

    let (w, h) = img.dimensions();
    let mut cb = match arboard::Clipboard::new() {
        Ok(cb) => cb,
        Err(err) => {
            warn!("clipboard: cannot open the system clipboard: {err}");
            return false;
        }
    };
    let data = arboard::ImageData {
        width: w as usize,
        height: h as usize,
        bytes: Cow::Owned(img.into_raw()),
    };
    match cb.set_image(data) {
        Ok(()) => {
            info!("clipboard: copied image ({w}x{h})");
            true
        }
        Err(err) => {
            warn!("clipboard: failed to copy image: {err}");
            false
        }
    }
}

/// worker: files first, then raw image, then text naming existing files.
fn read_clipboard() -> PastePayload {
    let mut cb = match arboard::Clipboard::new() {
        Ok(cb) => cb,
        Err(err) => {
            warn!("clipboard: cannot open the system clipboard: {err}");
            return PastePayload::Empty;
        }
    };

    // files copied in a file manager.
    if let Ok(paths) = cb.get().file_list() {
        let files = clean_paths(paths);
        if !files.is_empty() {
            return PastePayload::Files(files);
        }
    }

    match cb.get_image() {
        Ok(img) => {
            let (w, h) = (img.width as u32, img.height as u32);
            match image::RgbaImage::from_raw(w, h, img.bytes.into_owned()) {
                Some(image) => return PastePayload::Image(image),
                None => warn!("clipboard: malformed image data ({w}x{h})"),
            }
        }
        Err(err) => trace!("clipboard: no image data ({err})"),
    }

    // last resort: text that names files ("copy location", pasted paths).
    if let Ok(text) = cb.get_text() {
        let files = clean_paths(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(PathBuf::from)
                .collect(),
        );
        if !files.is_empty() {
            return PastePayload::Files(files);
        }
    }

    PastePayload::Empty
}

/// keep existing paths, dropping trailing `\r`: text/uri-list is CRLF on some
/// desktops but arboard splits on `\n` only, leaving it in the path.
fn clean_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths
        .into_iter()
        .map(trim_cr)
        .filter(|p| p.exists())
        .collect()
}

#[cfg(unix)]
fn trim_cr(p: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = p.as_os_str().as_bytes().to_vec();
    while bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn trim_cr(p: PathBuf) -> PathBuf {
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(color: [u8; 4]) -> image::RgbaImage {
        image::RgbaImage::from_pixel(64, 64, image::Rgba(color))
    }

    #[test]
    fn fingerprint_survives_small_reencoding_changes() {
        let original = image([120, 60, 30, 255]);
        let mut reencoded = original.clone();
        for pixel in reencoded.pixels_mut() {
            pixel.0[0] = pixel.0[0].saturating_add(2);
            pixel.0[1] = pixel.0[1].saturating_sub(1);
        }
        assert!(Fingerprint::of(&original).matches(&Fingerprint::of(&reencoded)));
    }

    #[test]
    fn fingerprint_rejects_a_different_picture() {
        assert!(!Fingerprint::of(&image([120, 60, 30, 255]))
            .matches(&Fingerprint::of(&image([30, 200, 30, 255]))));
    }

    #[test]
    fn fingerprint_rejects_a_different_size() {
        let small = image::RgbaImage::from_pixel(32, 32, image::Rgba([0, 0, 0, 255]));
        assert!(!Fingerprint::of(&small).matches(&Fingerprint::of(&image([0, 0, 0, 255]))));
    }

    fn saved_image(x: f32, y: f32, w: f32, h: f32, z: f32) -> SavedNode {
        SavedNode {
            kind: "image".to_string(),
            x,
            y,
            w,
            h,
            rot: 0.0,
            z,
            img_w: Some(w as i64),
            img_h: Some(h as i64),
            crop_x: Some(0.0),
            crop_y: Some(0.0),
            crop_w: Some(w),
            crop_h: Some(h),
            px_scale: Some(1.0),
            ..Default::default()
        }
    }

    fn selection(nodes: Vec<SavedNode>) -> ClipboardSelection {
        ClipboardSelection {
            source_root: PathBuf::from("/tmp/project"),
            nodes: nodes
                .into_iter()
                .map(|saved| ClipNode {
                    saved,
                    abs_src: None,
                })
                .collect(),
        }
    }

    #[test]
    fn paste_preserves_relative_positions_and_fits_the_view() {
        let view = Rect::from_corners(Vec2::ZERO, Vec2::new(300.0, 200.0));
        let at = Vec2::new(290.0, 150.0);
        let mut zc = ZCounter::default();
        let plan = plan_paste(
            selection(vec![
                saved_image(0.0, 0.0, 100.0, 100.0, 1.0),
                saved_image(100.0, 0.0, 100.0, 100.0, 2.0),
            ]),
            at,
            Some(view),
            &mut zc,
        );
        assert_eq!(plan.len(), 2);
        let a = plan[0].placement.pose;
        let b = plan[1].placement.pose;
        assert!((b.center.x - a.center.x - 100.0).abs() < 1e-4);
        let bounds = hit::aabb_of(&a).union(hit::aabb_of(&b));
        assert!(bounds.min.x >= view.min.x - 1e-4);
        assert!(bounds.max.x <= view.max.x + 1e-4);
        assert!(bounds.min.y >= view.min.y - 1e-4);
        assert!(bounds.max.y <= view.max.y + 1e-4);
    }

    #[test]
    fn paste_keeps_crop_flips_and_source() {
        let mut node = saved_image(10.0, 20.0, 30.0, 40.0, 5.0);
        node.crop_x = Some(4.0);
        node.crop_y = Some(6.0);
        node.crop_w = Some(20.0);
        node.crop_h = Some(24.0);
        node.px_scale = Some(0.5);
        node.flip_y = true;
        node.rot = 0.25;
        let mut copied = selection(vec![node]);
        copied.nodes[0].abs_src = Some(PathBuf::from("/tmp/source.png"));

        let mut zc = ZCounter::default();
        let plan = plan_paste(copied, Vec2::ZERO, None, &mut zc);
        assert_eq!(plan.len(), 1);
        let node = &plan[0];
        assert_eq!(node.abs_src.as_deref(), Some(Path::new("/tmp/source.png")));
        assert_eq!(
            node.placement.crop,
            Rect::from_corners(Vec2::new(4.0, 6.0), Vec2::new(24.0, 30.0))
        );
        assert!((node.placement.px_scale - 0.5).abs() < 1e-6);
        assert!(node.placement.flip_y);
        assert!((node.placement.pose.rot - 0.25).abs() < 1e-6);
        assert_eq!(node.placement.pose.size, Vec2::new(10.0, 12.0));
    }

    #[test]
    fn paste_rebases_z_above_existing_nodes() {
        let mut zc = ZCounter::default();
        let plan = plan_paste(
            selection(vec![
                saved_image(0.0, 0.0, 10.0, 10.0, 5.0),
                saved_image(20.0, 0.0, 10.0, 10.0, 7.0),
            ]),
            Vec2::ZERO,
            None,
            &mut zc,
        );
        let zs: Vec<f32> = plan.iter().map(|node| node.placement.z).collect();
        assert_eq!(zs, vec![2.0, 3.0]);
        assert_eq!(zc.0, 3.0);
    }

    #[test]
    fn paste_compacts_wide_z_gaps() {
        let mut zc = ZCounter::default();
        let plan = plan_paste(
            selection(vec![
                saved_image(0.0, 0.0, 10.0, 10.0, 15000.0),
                saved_image(20.0, 0.0, 10.0, 10.0, 1.0),
                saved_image(40.0, 0.0, 10.0, 10.0, 9000.0),
            ]),
            Vec2::ZERO,
            None,
            &mut zc,
        );
        let zs: Vec<f32> = plan.iter().map(|node| node.placement.z).collect();
        assert_eq!(zs, vec![4.0, 2.0, 3.0]);
        assert_eq!(zc.0, 4.0);
    }

    #[test]
    fn oversized_group_is_centred_in_the_view() {
        let view = Rect::from_corners(Vec2::ZERO, Vec2::new(100.0, 100.0));
        let delta = fit_translation(
            Rect::from_corners(Vec2::new(0.0, 0.0), Vec2::new(300.0, 40.0)),
            Vec2::new(10.0, 10.0),
            Some(view),
        );
        assert!((delta.x - -100.0).abs() < 1e-4);
        assert!((delta.y - 0.0).abs() < 1e-4);
    }
}
