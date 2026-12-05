//! startup update check: one background request per launch. windows installs
//! can download and install the latest release silently; other builds open the
//! release page.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bevy::ecs::system::NonSendMut;
use bevy::prelude::*;
use bevy_egui::{EguiContexts, egui};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dialogs::{DialogResults, Dialogs, MessageId};
use crate::project::local;

const API_URL: &str = "https://api.github.com/repos/ZSPFX/refcanvas/releases/latest";
const RELEASES_URL: &str = "https://github.com/ZSPFX/refcanvas/releases/latest";
const RELEASE_PREFIX: &str = "https://github.com/ZSPFX/refcanvas/";
const WINDOWS_INSTALLER_SUFFIX: &str = "-windows-x64-installer.exe";
const UPDATE_DIR: &str = "refcanvas-update";
#[cfg(target_os = "windows")]
const INSTALLED_MARKER: &str = "refcanvas.installed";

pub struct UpdatePlugin;

impl Plugin for UpdatePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<UpdateStatus>()
            .add_systems(Startup, start_check)
            .add_systems(Update, (poll_check, answer_prompt, poll_download).chain());
    }
}

/// update availability, download progress and the badge shown while running an
/// older version.
#[derive(Resource, Default)]
pub struct UpdateStatus {
    pub latest: Option<Version>,
    pub declined: bool,
    stored: Stored,
    pending: Option<Arc<Mutex<Option<Result<Latest, String>>>>>,
    prompted_this_run: bool,
    release: Option<Latest>,
    download: Option<DownloadJob>,
    phase: UpdatePhase,
    /// a badge click asked for the update dialog again.
    reopen_prompt: bool,
}

impl UpdateStatus {
    /// ask the update system to reopen the same prompt on the next poll.
    pub fn request_prompt(&mut self) {
        self.reopen_prompt = true;
    }

    /// yellow status label, or none when up to date or no newer release known.
    pub fn badge_text(&self) -> Option<String> {
        if !self.declined || !matches!(self.phase, UpdatePhase::Idle | UpdatePhase::Failed(_)) {
            return None;
        }
        let latest = self.latest.as_ref()?;
        if latest <= &current_version() {
            return None;
        }
        Some(format!(
            "v{} (v{latest} latest. please update)",
            env!("CARGO_PKG_VERSION")
        ))
    }

    /// transient update text shown in the hud.
    pub fn progress_text(&self) -> Option<String> {
        match &self.phase {
            UpdatePhase::Idle => None,
            UpdatePhase::Downloading { received, total } => {
                let percent = if *total > 0 {
                    (*received as f64 / *total as f64 * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                Some(format!("downloading update {percent:.0}%"))
            }
            UpdatePhase::Installing => Some("installing update...".to_string()),
            UpdatePhase::Failed(err) => Some(format!("update failed: {err}")),
        }
    }
}

#[derive(Default)]
enum UpdatePhase {
    #[default]
    Idle,
    Downloading {
        received: u64,
        total: u64,
    },
    Installing,
    Failed(String),
}

#[derive(Clone, Debug)]
struct Latest {
    version: Version,
    url: String,
    installer: Option<Asset>,
    checksum: Option<Asset>,
}

#[derive(Clone, Debug)]
struct Asset {
    name: String,
    url: String,
    size: u64,
}

struct DownloadJob {
    version: Version,
    received: Arc<AtomicU64>,
    total: u64,
    result: Arc<Mutex<Option<Result<Downloaded, String>>>>,
}

struct Downloaded {
    installer: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct Stored {
    #[serde(default)]
    latest_version: Option<String>,
    #[serde(default)]
    latest_url: Option<String>,
    #[serde(default)]
    prompted_version: Option<String>,
    #[serde(default)]
    declined_version: Option<String>,
}

impl Stored {
    fn load() -> Self {
        let Some(path) = state_path() else {
            return Self::default();
        };
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self) {
        let Some(path) = state_path() else {
            return;
        };
        local::write_json(&path, self);
    }
}

fn state_path() -> Option<std::path::PathBuf> {
    local::data_root().map(|root| root.join("update.json"))
}

fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| Version::new(0, 0, 0))
}

fn parse_tag(tag: &str) -> Result<Version, semver::Error> {
    Version::parse(tag.trim().trim_start_matches('v'))
}

fn disabled() -> bool {
    std::env::var("REF_NO_UPDATE_CHECK")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
}

fn start_check(mut status: ResMut<UpdateStatus>) {
    status.stored = Stored::load();
    status.phase = UpdatePhase::Idle;
    status.download = None;
    status.release = None;
    status.reopen_prompt = false;
    let current = current_version();

    if let Some(version) = status
        .stored
        .latest_version
        .as_deref()
        .and_then(|text| Version::parse(text).ok())
    {
        if version > current {
            status.declined =
                status.stored.declined_version.as_deref() == Some(version.to_string().as_str());
            status.latest = Some(version);
        }
    }

    if disabled() {
        return;
    }

    let slot = Arc::new(Mutex::new(None));
    status.pending = Some(slot.clone());
    std::thread::spawn(move || {
        let result = fetch_latest();
        if let Ok(mut slot) = slot.lock() {
            *slot = Some(result);
        }
    });
}

fn poll_check(mut status: ResMut<UpdateStatus>, mut dialogs: NonSendMut<Dialogs>) {
    if status.reopen_prompt
        && let Some(latest) = status.release.clone()
    {
        status.reopen_prompt = false;
        if !dialogs.is_open() {
            show_prompt(&mut dialogs, &latest);
        }
    }

    let Some(slot) = status.pending.clone() else {
        return;
    };
    let result = slot.lock().ok().and_then(|mut slot| slot.take());
    let Some(result) = result else {
        return;
    };
    status.pending = None;

    let latest = match result {
        Ok(latest) => latest,
        Err(err) => {
            debug!("update check failed: {err}");
            return;
        }
    };

    let current = current_version();
    let latest_text = latest.version.to_string();

    if latest.version <= current {
        if status.stored.latest_version.is_some() {
            status.stored.latest_version = None;
            status.stored.latest_url = None;
            status.stored.prompted_version = None;
            status.stored.declined_version = None;
            status.stored.save();
        }
        status.latest = None;
        status.declined = false;
        status.reopen_prompt = false;
        return;
    }

    let was_declined = status.stored.declined_version.as_deref() == Some(latest_text.as_str());
    status.latest = Some(latest.version.clone());
    status.declined = was_declined;
    status.release = Some(latest.clone());

    let already_prompted = status.stored.prompted_version.as_deref() == Some(latest_text.as_str());
    let should_prompt = !was_declined && !already_prompted && !status.prompted_this_run;
    let reopen = std::mem::take(&mut status.reopen_prompt);

    status.stored.latest_version = Some(latest_text.clone());
    status.stored.latest_url = Some(latest.url.clone());

    if should_prompt || reopen {
        status.prompted_this_run = true;
        status.stored.prompted_version = Some(latest_text);
        status.stored.save();
        // native async dialog: the answer arrives in answer_prompt.
        if !dialogs.is_open() {
            show_prompt(&mut dialogs, &latest);
        }
    } else if status.stored.declined_version.as_deref() == Some(latest_text.as_str()) {
        status.declined = true;
    }
}

fn show_prompt(dialogs: &mut Dialogs, latest: &Latest) {
    dialogs.ask(
        "Update available",
        prompt_text(latest),
        MessageId::UpdateAvailable {
            version: latest.version.to_string(),
            url: latest.url.clone(),
        },
    );
}

fn answer_prompt(
    mut status: ResMut<UpdateStatus>,
    mut results: ResMut<DialogResults>,
    mut contexts: EguiContexts,
) {
    let answers: Vec<(MessageId, rfd::MessageDialogResult)> = std::mem::take(&mut results.messages);
    for (id, answer) in answers {
        let MessageId::UpdateAvailable { version, url } = id;
        if matches!(answer, rfd::MessageDialogResult::Yes) {
            let latest = status.release.clone().filter(can_auto_install);
            if let Some(latest) = latest {
                start_download(&mut status, latest);
            } else {
                open_url(&mut contexts, &url);
            }
        }
        status.stored.declined_version = Some(version);
        status.declined = true;
        status.stored.save();
    }
}

fn prompt_text(latest: &Latest) -> String {
    if can_auto_install(latest) {
        format!(
            "refcanvas v{} is available. Download and install it now?",
            latest.version
        )
    } else {
        format!(
            "refcanvas v{} is available. You have v{}. Open the release page to download it?",
            latest.version,
            env!("CARGO_PKG_VERSION")
        )
    }
}

fn can_auto_install(latest: &Latest) -> bool {
    installed_build() && latest.installer.is_some() && latest.checksum.is_some()
}

#[cfg(target_os = "windows")]
fn installed_build() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent()
                .map(|dir| dir.join(INSTALLED_MARKER).is_file())
        })
        .unwrap_or(false)
}

#[cfg(not(target_os = "windows"))]
fn installed_build() -> bool {
    false
}

fn start_download(status: &mut UpdateStatus, latest: Latest) {
    if status.download.is_some() {
        return;
    }
    let (Some(installer), Some(checksum)) = (latest.installer, latest.checksum) else {
        return;
    };
    let dir = std::env::temp_dir().join(UPDATE_DIR);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        status.phase = UpdatePhase::Failed(format!("cannot create temp dir: {err}"));
        return;
    }
    let dest = dir.join(&installer.name);
    let received = Arc::new(AtomicU64::new(0));
    let result = Arc::new(Mutex::new(None));
    let total = installer.size;
    status.phase = UpdatePhase::Downloading { received: 0, total };
    status.download = Some(DownloadJob {
        version: latest.version,
        received: received.clone(),
        total,
        result: result.clone(),
    });

    std::thread::spawn(move || {
        let outcome = download_update(&installer, &checksum, &dest, &received);
        if let Ok(mut slot) = result.lock() {
            *slot = Some(outcome);
        }
    });
}

fn poll_download(mut status: ResMut<UpdateStatus>, mut exit: MessageWriter<AppExit>) {
    let Some((received, total, result_slot)) = status.download.as_ref().map(|job| {
        (
            job.received.load(Ordering::Relaxed),
            job.total,
            job.result.clone(),
        )
    }) else {
        return;
    };
    if let UpdatePhase::Downloading {
        received: current,
        total: current_total,
    } = &mut status.phase
    {
        *current = received;
        *current_total = total;
    }

    let result = result_slot.lock().ok().and_then(|mut slot| slot.take());
    let Some(result) = result else {
        return;
    };
    let job = status.download.take().expect("download job exists");
    match result {
        Ok(downloaded) => {
            status.phase = UpdatePhase::Installing;
            match launch_installer(&downloaded.installer) {
                Ok(()) => {
                    info!("update: installing v{}", job.version);
                    exit.write(AppExit::Success);
                }
                Err(err) => {
                    warn!("update: cannot launch installer: {err}");
                    status.phase = UpdatePhase::Failed(format!("installer launch failed: {err}"));
                    retry_after_failure(&mut status);
                }
            }
        }
        Err(err) => {
            warn!("update: download failed: {err}");
            status.phase = UpdatePhase::Failed(err);
            retry_after_failure(&mut status);
        }
    }
}

fn retry_after_failure(status: &mut UpdateStatus) {
    let Some(latest) = status.latest.as_ref() else {
        return;
    };
    let version = latest.to_string();
    if status.stored.prompted_version.as_deref() == Some(version.as_str()) {
        status.stored.prompted_version = None;
    }
    if status.stored.declined_version.as_deref() == Some(version.as_str()) {
        status.stored.declined_version = None;
    }
    status.declined = false;
    status.stored.save();
}

fn download_update(
    installer: &Asset,
    checksum: &Asset,
    dest: &Path,
    progress: &AtomicU64,
) -> Result<Downloaded, String> {
    let result = (|| {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30 * 60)))
            .build()
            .into();

        let checksum_text = agent
            .get(&checksum.url)
            .header(
                "User-Agent",
                concat!("refcanvas/", env!("CARGO_PKG_VERSION")),
            )
            .call()
            .map_err(|err| format!("checksum request failed: {err}"))?
            .body_mut()
            .read_to_string()
            .map_err(|err| format!("checksum body failed: {err}"))?;
        let expected = parse_checksum(&checksum_text)
            .ok_or_else(|| "checksum file is malformed".to_string())?;

        let _ = std::fs::remove_file(dest);
        let mut response = agent
            .get(&installer.url)
            .header(
                "User-Agent",
                concat!("refcanvas/", env!("CARGO_PKG_VERSION")),
            )
            .call()
            .map_err(|err| format!("installer request failed: {err}"))?;
        let mut reader = response.body_mut().as_reader();
        let mut file =
            File::create(dest).map_err(|err| format!("cannot create installer file: {err}"))?;
        let mut buffer = [0u8; 64 * 1024];
        let mut written = 0u64;
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|err| format!("installer read failed: {err}"))?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])
                .map_err(|err| format!("installer write failed: {err}"))?;
            written += read as u64;
            progress.fetch_add(read as u64, Ordering::Relaxed);
        }
        file.sync_all()
            .map_err(|err| format!("installer sync failed: {err}"))?;

        if installer.size > 0 && written != installer.size {
            return Err(format!(
                "installer size mismatch: got {written}, expected {}",
                installer.size
            ));
        }
        let actual = sha256_file(dest)?;
        if actual != expected {
            return Err("installer checksum mismatch".to_string());
        }
        Ok(Downloaded {
            installer: dest.to_path_buf(),
        })
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(dest);
    }
    result
}

fn parse_checksum(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|word| word.len() == 64 && word.chars().all(|ch| ch.is_ascii_hexdigit()))
        .map(|word| word.to_ascii_lowercase())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|err| format!("cannot open installer: {err}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|err| format!("cannot hash installer: {err}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(target_os = "windows")]
fn launch_installer(path: &Path) -> Result<(), String> {
    // the silent installer retries replacing the exe for 30s while this
    // process exits; detaching fully avoids inheriting its handles.
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    Command::new(path)
        .arg("/S")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

#[cfg(not(target_os = "windows"))]
fn launch_installer(path: &Path) -> Result<(), String> {
    Command::new(path)
        .arg("/S")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|err| err.to_string())
}

fn open_url(contexts: &mut EguiContexts, url: &str) {
    match contexts.ctx_mut() {
        Ok(ctx) => ctx.open_url(egui::OpenUrl::new_tab(url)),
        Err(err) => warn!("could not open update link: {err}"),
    }
}

fn fetch_latest() -> Result<Latest, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(6)))
        .build()
        .into();

    let body = agent
        .get(API_URL)
        .header(
            "User-Agent",
            concat!("refcanvas/", env!("CARGO_PKG_VERSION")),
        )
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|err| format!("request failed: {err}"))?
        .body_mut()
        .read_to_string()
        .map_err(|err| format!("response body failed: {err}"))?;

    #[derive(Deserialize)]
    struct Release {
        tag_name: String,
        html_url: String,
        #[serde(default)]
        prerelease: bool,
        #[serde(default)]
        assets: Vec<ReleaseAsset>,
    }

    #[derive(Deserialize)]
    struct ReleaseAsset {
        name: String,
        browser_download_url: String,
        #[serde(default)]
        size: u64,
    }

    let release: Release =
        serde_json::from_str(&body).map_err(|err| format!("release json failed: {err}"))?;
    if release.prerelease {
        return Err("latest release is a pre-release".to_string());
    }
    let version = parse_tag(&release.tag_name).map_err(|err| format!("bad tag: {err}"))?;
    let url = if release.html_url.starts_with(RELEASE_PREFIX) {
        release.html_url
    } else {
        RELEASES_URL.to_string()
    };
    let assets: Vec<Asset> = release
        .assets
        .into_iter()
        .map(|asset| Asset {
            name: asset.name,
            url: asset.browser_download_url,
            size: asset.size,
        })
        .collect();
    let setup_name = format!("refcanvas-{version}{WINDOWS_INSTALLER_SUFFIX}");
    let installer = assets
        .iter()
        .find(|asset| asset.name == setup_name)
        .or_else(|| {
            assets
                .iter()
                .find(|asset| asset.name.ends_with(WINDOWS_INSTALLER_SUFFIX))
        })
        .cloned();
    let checksum = installer.as_ref().and_then(|installer| {
        let name = format!("{}.sha256", installer.name);
        assets.iter().find(|asset| asset.name == name).cloned()
    });
    Ok(Latest {
        version,
        url,
        installer,
        checksum,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_are_normalized() {
        assert_eq!(parse_tag("v0.2.0").unwrap(), Version::new(0, 2, 0));
        assert_eq!(parse_tag("0.2.0").unwrap(), Version::new(0, 2, 0));
        assert_eq!(parse_tag(" v1.2.3 ").unwrap(), Version::new(1, 2, 3));
        assert!(parse_tag("not-a-version").is_err());
    }

    #[test]
    fn checksum_is_read_from_a_standard_file() {
        let hash = "a".repeat(64);
        assert_eq!(parse_checksum(&format!("{hash}  setup.exe\n")), Some(hash));
        assert_eq!(parse_checksum("not a checksum"), None);
    }

    /// build just enough status for the badge rules; neighbours derive from the
    /// running version (Cargo.toml) instead of hard-coded releases.
    fn badge(latest: Option<&str>, acknowledged: bool) -> Option<String> {
        let status = UpdateStatus {
            latest: latest.and_then(|v| Version::parse(v).ok()),
            declined: acknowledged,
            ..Default::default()
        };
        status.badge_text()
    }

    #[test]
    fn badge_shows_only_for_a_newer_acknowledged_release() {
        let current = current_version();
        let newer = format!("{}.{}.{}", current.major, current.minor, current.patch + 1);
        let same = current.to_string();
        let older = format!(
            "{}.{}.{}",
            current.major,
            current.minor,
            current.patch.saturating_sub(1)
        );

        assert!(badge(Some(&newer), true).is_some_and(|text| text.contains(&newer)));
        assert_eq!(badge(Some(&newer), false), None);
        assert_eq!(badge(Some(&same), true), None);
        assert_eq!(badge(Some(&older), true), None);
        assert_eq!(badge(None, true), None);
    }

    #[test]
    fn only_newer_versions_alert() {
        let current = Version::new(0, 1, 4);
        assert!(Version::new(0, 1, 5) > current);
        assert!(Version::new(0, 2, 0) > current);
        assert!(Version::new(0, 1, 4) <= current);
        assert!(Version::new(0, 1, 3) <= current);
    }
}
