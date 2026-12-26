// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors

//! The parts of the plugin together.

use crate::engine::{Engine, State};
use crate::error::{CaptureError, Result};
use crate::finder;
use crate::focus::focuser::Focuser;
use crate::focus::practice::{Practice, PracticeSettings};
use crate::focus::{Focus, FocusSettings};
use crate::settings::{self, CaptureSettings, Options, RecordingRequest};
use crate::source::{Computer, Source};
use ferrosky_plugin::Host;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

const CAPTURE_FILE: &str = "capture.json";
const FOCUS_FILE: &str = "focus.json";
/// Clients get at most this many events per second.
const EVENT_PAUSE: Duration = Duration::from_millis(250);
/// How often the focuser is asked for its position while the sharpness is shown.
const POSITION_PAUSE: Duration = Duration::from_secs(2);

/// The plugin. Cloning is cheap.
#[derive(Clone)]
pub struct App {
    /// Runs the camera.
    pub engine: Engine,
    /// Helps to focus.
    pub focus: Focus,
    /// The practice scene.
    pub practice: Practice,
    practising: Arc<AtomicBool>,
    capture: Arc<Mutex<CaptureSettings>>,
}

impl App {
    /// Everything at rest.
    ///
    /// # Errors
    /// No thread could be started.
    pub fn new() -> std::io::Result<Self> {
        let (focus, tap) = Focus::new(FocusSettings::default())?;
        Ok(Self {
            engine: Engine::new(tap),
            focus,
            practice: Practice::default(),
            practising: Arc::default(),
            capture: Arc::default(),
        })
    }

    /// Load what was set before, and keep the clients up to date until the plugin ends.
    pub async fn run(self, host: Host) {
        let folder = host.data_dir().to_owned();
        // What was used last belongs to this computer, not to the profile, so it is no setting.
        let read = move || {
            (
                settings::load(&folder.join(CAPTURE_FILE)),
                settings::load(&folder.join(FOCUS_FILE)),
            )
        };
        if let Ok((capture, focus)) = tokio::task::spawn_blocking(read).await {
            *self.capture.lock().unwrap_or_else(PoisonError::into_inner) = capture;
            if let Err(error) = self.focus.configure(focus) {
                eprintln!("the saved focus settings are not used: {error}");
            }
        }
        let (mut engine, mut focus) = (self.engine.changes(), self.focus.changes());
        let mut position = tokio::time::interval(POSITION_PAUSE);
        let mut healthy = true;
        loop {
            tokio::select! {
                () = host.stopping().cancelled() => break,
                _ = engine.changed() => {}
                _ = focus.changed() => {}
                _ = position.tick() => {
                    self.note_position(&host).await;
                    continue;
                }
            }
            tokio::time::sleep(EVENT_PAUSE).await;
            engine.mark_unchanged();
            focus.mark_unchanged();
            let status = self.engine.status();
            let broken = matches!(
                status.stop_reason,
                Some("writer-error" | "camera-error" | "camera-disconnected")
            );
            let ok = !(status.state == State::Error && broken);
            if ok != healthy {
                healthy = ok;
                host.health(ok, status.error.as_deref());
            }
            host.event("status", &status);
            host.event("focus", &crate::routes::focus_status(&self));
        }
        self.focus.stop();
        self.engine.stop("plugin-stopped").await;
    }

    async fn note_position(&self, host: &Host) {
        let wanted = self.engine.state() == State::Previewing && self.focus.settings().enabled;
        if wanted && let Ok(device) = self.focuser(host).read().await {
            self.focus.note_position(device.position);
        }
    }

    /// Whether the practice scene is used.
    pub fn practising(&self) -> bool {
        self.practising.load(Relaxed)
    }

    /// The camera or the practice scene.
    pub fn source(&self, host: &Host) -> Source {
        if self.practising() {
            Source::Practice(self.practice.clone())
        } else {
            Source::Camera(host.clone())
        }
    }

    /// The focuser that belongs to the source.
    pub fn focuser(&self, host: &Host) -> Focuser {
        if self.practising() {
            Focuser::Practice(self.practice.clone())
        } else {
            Focuser::Real(host.clone())
        }
    }

    /// Go to the practice scene, or back to the camera with `None`.
    ///
    /// # Errors
    /// A recording or focus job runs, or a value is out of range.
    pub async fn practise(&self, host: &Host, scene: Option<PracticeSettings>) -> Result<()> {
        self.focus.ensure_idle()?;
        self.ensure_not_recording()?;
        self.engine.stop("replaced").await;
        let Some(scene) = scene else {
            self.practising.store(false, Relaxed);
            return Ok(());
        };
        let target = scene.target;
        self.practice.configure(scene)?;
        self.practising.store(true, Relaxed);
        let focus = self.focus.settings();
        self.focus.configure(FocusSettings {
            enabled: true,
            target,
            region: None,
            ..focus
        })?;
        self.engine
            .start_preview(
                &self.source(host),
                CaptureSettings::default(),
                &options(host)?,
                &Computer::read(host).await,
            )
            .await
    }

    /// Refuse during a recording.
    ///
    /// # Errors
    /// A recording runs.
    pub fn ensure_not_recording(&self) -> Result<()> {
        if self.engine.is_active() && self.engine.state() != State::Previewing {
            return Err(CaptureError::new(
                "recording-busy",
                "A recording is running. Stop it first.",
            ));
        }
        Ok(())
    }

    /// How the camera runs next time.
    pub fn capture(&self) -> CaptureSettings {
        self.capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Change how the camera runs, and keep it for the next start.
    ///
    /// # Errors
    /// The disk failed.
    pub async fn set_capture(&self, host: &Host, capture: CaptureSettings) -> Result<()> {
        *self.capture.lock().unwrap_or_else(PoisonError::into_inner) = capture.clone();
        keep(host, CAPTURE_FILE, capture).await
    }

    /// Change the focus settings, and keep them for the next start.
    ///
    /// # Errors
    /// A focus job runs, a value is out of range, or the disk failed.
    pub async fn set_focus(&self, host: &Host, focus: FocusSettings) -> Result<()> {
        self.focus.configure(focus.clone())?;
        keep(host, FOCUS_FILE, focus).await
    }

    /// Start the preview, or start it again with other settings.
    ///
    /// # Errors
    /// The camera is in use or cannot do this.
    pub async fn start_preview(&self, host: &Host, capture: CaptureSettings) -> Result<()> {
        self.focus.ensure_idle()?;
        self.ensure_not_recording()?;
        let (options, computer) = (options(host)?, Computer::read(host).await);
        self.engine.stop("replaced").await;
        self.engine
            .start_preview(&self.source(host), capture, &options, &computer)
            .await
    }

    /// Look for the planet on the whole sensor and put the region around it. The preview runs on the
    /// whole sensor afterwards.
    ///
    /// # Errors
    /// The camera is in use, or there is no clear object.
    pub async fn locate(
        &self,
        host: &Host,
        source: &Source,
        capture: &CaptureSettings,
    ) -> Result<CaptureSettings> {
        let whole = capture.whole();
        if !self.engine.previews(&whole) {
            let (options, computer) = (options(host)?, Computer::read(host).await);
            self.engine.stop("replaced").await;
            self.engine
                .start_preview(source, whole, &options, &computer)
                .await?;
        }
        let frame = self.engine.next_frame().await?;
        let sensor = (frame.layout.width, frame.layout.height);
        let found = tokio::task::spawn_blocking(move || finder::find(&frame)).await;
        let object = found.map_err(|error| CaptureError::new("io-error", error.to_string()))??;
        capture.around(&object, sensor)
    }

    /// Put the region of the preview around the planet.
    ///
    /// # Errors
    /// As [`App::locate`]; then the preview is as before.
    pub async fn find_planet(&self, host: &Host) -> Result<()> {
        self.ensure_region_free()?;
        let (before, running) = (self.capture(), self.engine.state() == State::Previewing);
        let moved = async {
            let capture = self.locate(host, &self.source(host), &before).await?;
            self.start_preview(host, capture.clone()).await?;
            Ok(capture)
        };
        match moved.await {
            Ok(capture) => self.set_capture(host, capture).await,
            Err(error) => {
                if running {
                    let _ = self.start_preview(host, before).await;
                } else {
                    self.engine.stop("manual").await;
                }
                Err(error)
            }
        }
    }

    /// Move the region: to these edges, or to the middle of the sensor. A running preview starts
    /// again.
    ///
    /// # Errors
    /// There is no region, or it does not fit there.
    pub async fn move_region(&self, host: &Host, edges: Option<(u32, u32)>) -> Result<()> {
        self.ensure_region_free()?;
        let mut capture = self.capture();
        (capture.left, capture.top) = edges.unzip();
        let region = capture.check(&self.source(host).info().await?)?;
        if region.is_none() && edges.is_some() {
            return Err(CaptureError::new(
                "invalid-region",
                "The whole sensor is in use. Choose the size of a region first.",
            ));
        }
        if self.engine.state() == State::Previewing {
            self.start_preview(host, capture.clone()).await?;
        }
        self.set_capture(host, capture).await
    }

    fn ensure_region_free(&self) -> Result<()> {
        self.focus.ensure_idle()?;
        self.ensure_not_recording()?;
        if self.practising() {
            return Err(CaptureError::new(
                "practice-active",
                "The practice scene has no region. End practising first.",
            ));
        }
        Ok(())
    }

    /// Start a recording.
    ///
    /// # Errors
    /// The camera is in use or cannot do this, or the file cannot be written.
    pub async fn start_recording(
        &self,
        host: &Host,
        source: &Source,
        capture: CaptureSettings,
        request: RecordingRequest,
    ) -> Result<()> {
        let (options, computer) = (options(host)?, Computer::read(host).await);
        let folders = folders(host, &computer);
        self.engine
            .start_recording(source, capture, request, &options, &computer, &folders)
            .await
    }
}

/// The section in the settings of Ferrosky.
///
/// # Errors
/// A value is out of range.
pub fn options(host: &Host) -> Result<Options> {
    Options::from_value(&host.settings())
}

/// Folders for recordings when none is chosen.
pub fn folders(host: &Host, computer: &Computer) -> Vec<PathBuf> {
    computer
        .images
        .iter()
        .cloned()
        .chain([host.data_dir().join("recordings")])
        .collect()
}

async fn keep(host: &Host, file: &str, value: impl Serialize + Send + 'static) -> Result<()> {
    let path = host.data_dir().join(file);
    let saved = tokio::task::spawn_blocking(move || settings::save(&path, &value)).await;
    saved.unwrap_or_else(|error| Err(CaptureError::new("io-error", error.to_string())))
}
