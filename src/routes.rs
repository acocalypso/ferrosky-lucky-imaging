// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/LuckyCaptureApi.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusApi.cs

//! The routes below `/plugins/lucky-imaging/api`.

use crate::app::{App, folders, options};
use crate::avi;
use crate::error::{CaptureError, Result};
use crate::focus::Consent;
use crate::focus::practice::PracticeSettings;
use crate::paths;
use crate::ser;
use crate::settings::{CaptureSettings, RecordingRequest, from_form, object, overlay};
use crate::source::{CameraInfo, Computer};
use ferrosky_plugin::{Request, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

/// Scores that the chart shows.
const CHART_POINTS: usize = 200;

/// Answer a call.
pub async fn answer(app: App, request: Request) -> Response {
    route(&app, &request).await.unwrap_or_else(Response::from)
}

/// Steps or a position, with the consent of the user.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Move {
    steps: Option<i64>,
    position: Option<i64>,
    #[serde(flatten)]
    consent: Consent,
}

/// Where a region begins, in binned pixels.
#[derive(Deserialize)]
struct Edges {
    left: u32,
    top: u32,
}

/// The settings of the camera that a form asks for.
async fn form(app: &App, request: &Request) -> Result<CaptureSettings> {
    let (base, host) = (app.capture(), &request.host);
    // Only a region with a position of its own needs the size of the sensor.
    let camera = if (base.left, base.top) == (None, None) {
        CameraInfo::default()
    } else {
        app.source(host).info().await?
    };
    from_form(&base, &request.body, &camera)
}

async fn route(app: &App, request: &Request) -> Result<Response> {
    let (host, body) = (&request.host, request.body.as_slice());
    let status = || Response::json(&app.engine.status());
    Ok(
        match (request.method.as_str(), request.path.trim_end_matches('/')) {
            ("GET", "/health") => {
                let status = app.engine.status();
                Response::json(
                    &json!({ "ok": status.error.is_none(), "text": status.text, "version": env!("CARGO_PKG_VERSION") }),
                )
            }
            ("GET", "/capabilities") => {
                let camera = app.source(host).info().await?;
                Response::json(&json!({
                    "camera": camera,
                    "practice": app.practising(),
                    "formats": { "SER": true, "AVI": avi::available() },
                }))
            }
            ("GET", "/settings") => settings(app),
            ("PUT", "/settings") => {
                let capture: CaptureSettings = serde_json::from_value(object(body)?)?;
                app.set_capture(host, capture).await?;
                settings(app)
            }
            ("GET", "/status") => status(),
            ("POST", "/preview/start") => {
                let capture = form(app, request).await?;
                app.start_preview(host, capture.clone()).await?;
                // Only settings that work are kept.
                app.set_capture(host, capture).await?;
                status()
            }
            ("POST", "/recording/start") => {
                let capture = form(app, request).await?;
                let wanted: RecordingRequest = serde_json::from_value(object(body)?)?;
                app.start_recording(host, &app.source(host), capture.clone(), wanted)
                    .await?;
                app.set_capture(host, capture).await?;
                status()
            }
            ("POST", "/stop" | "/preview/stop" | "/recording/stop") => {
                app.engine.stop("manual").await;
                status()
            }
            ("POST", "/region/find") => {
                app.find_planet(host).await?;
                status()
            }
            ("POST", "/region/middle") => {
                app.move_region(host, None).await?;
                settings(app)
            }
            ("PUT", "/region/position") => {
                let edges: Edges = serde_json::from_value(object(body)?)?;
                app.move_region(host, Some((edges.left, edges.top))).await?;
                settings(app)
            }
            ("POST", "/recording/recover") => recover(app, request).await?,
            ("POST", "/snapshot") => {
                let target = object(body)?["target"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let folders = folders(host, &Computer::read(host).await);
                let path = app
                    .engine
                    .snapshot(&options(host)?, &folders, &target)
                    .await?;
                Response::json(&json!({ "path": path }))
            }
            ("GET", "/preview") => match app.engine.preview() {
                Some(image) => Response::new("image/png", image.to_vec()),
                None => {
                    return Err(CaptureError::new(
                        "preview-unavailable",
                        "Start the preview to see a picture.",
                    ));
                }
            },
            ("GET", "/histogram") => match app.engine.histogram() {
                Some(histogram) => Response::json(&*histogram),
                None => {
                    return Err(CaptureError::new(
                        "preview-unavailable",
                        "Start the preview to see the brightness.",
                    ));
                }
            },
            _ => focus_route(app, request).await?,
        },
    )
}

async fn focus_route(app: &App, request: &Request) -> Result<Response> {
    let (host, body) = (&request.host, request.body.as_slice());
    let focus = || Response::json(&focus_status(app));
    Ok(
        match (request.method.as_str(), request.path.trim_end_matches('/')) {
            ("GET", "/focus") => focus(),
            ("GET", "/focus/metrics") => Response::json(&app.focus.metrics()),
            ("GET", "/focus/settings") => Response::json(&app.focus.settings()),
            ("PUT", "/focus/settings") => {
                let changed = overlay(&app.focus.settings(), body)?;
                app.set_focus(host, changed).await?;
                Response::json(&app.focus.settings())
            }
            ("GET", "/focus/practice") => Response::json(
                &json!({ "active": app.practising(), "scene": app.practice.settings() }),
            ),
            ("POST", "/focus/practice") => {
                app.practise(host, Some(overlay(&PracticeSettings::default(), body)?))
                    .await?;
                focus()
            }
            ("DELETE", "/focus/practice") => {
                app.practise(host, None).await?;
                focus()
            }
            ("POST", "/focus/move") => {
                let wanted: Move = serde_json::from_value(object(body)?)?;
                let (value, relative) = match (wanted.steps, wanted.position) {
                    (Some(steps), None) => (steps, true),
                    (None, Some(position)) => (position, false),
                    _ => {
                        return Err(CaptureError::new(
                            "invalid-input",
                            "Give either steps or a position.",
                        ));
                    }
                };
                app.focus
                    .start_move(
                        &app.engine,
                        app.focuser(host),
                        value,
                        relative,
                        wanted.consent,
                    )
                    .await?;
                focus()
            }
            ("POST", "/focus/auto") => {
                let consent: Consent = serde_json::from_value(object(body)?)?;
                app.focus
                    .start_search(&app.engine, app.focuser(host), consent)
                    .await?;
                focus()
            }
            ("POST", "/focus/stop") => {
                app.focus.stop();
                app.focus.finished().await;
                focus()
            }
            _ => Response::problem(404, "Lucky imaging has no such route."),
        },
    )
}

fn settings(app: &App) -> Response {
    let capture = app.capture();
    let mut value = serde_json::to_value(&capture).unwrap_or_default();
    value["summary"] = capture.summary().into();
    Response::json(&value)
}

/// What the focus panel shows.
pub fn focus_status(app: &App) -> Value {
    let (job, metrics) = (app.focus.job(), app.focus.metrics());
    let latest = metrics.last();
    let shown = &metrics[metrics.len().saturating_sub(CHART_POINTS)..];
    let scores: Vec<f64> = shown
        .iter()
        .filter(|metric| metric.valid)
        .map(|metric| metric.score)
        .collect();
    let curve: Vec<(i64, f64)> = job
        .points
        .iter()
        .map(|point| (point.position, point.score))
        .collect();
    json!({
        "busy": app.focus.busy(),
        "practice": app.practising(),
        "text": if job.text.is_empty() { "No search yet" } else { &job.text },
        "source": if app.practising() { "Practice scene and practice focuser" } else { "Your camera and focuser" },
        "sharpness": latest.filter(|metric| metric.valid).map(|metric| metric.score),
        "sharpnessText": latest.map_or("Start the preview first".to_owned(), describe),
        "position": latest.map(|metric| metric.position),
        "latest": latest,
        "scores": scores,
        "curve": curve,
        "job": job,
    })
}

/// A measurement in words.
fn describe(metric: &crate::focus::metric::Metric) -> String {
    let Some(flag) = metric.flags.first() else {
        return format!("{:.1}, larger is sharper", metric.score);
    };
    match *flag {
        "saturated" => "The picture is too bright: use a shorter exposure or less gain",
        "underexposed" => "The picture is too dark: use a longer exposure or more gain",
        "target-lost" => "The target is not in the picture, or too dark",
        "target-clipped" => "The planet touches the edge of the picture",
        "low-contrast" => "The picture has too little detail to focus on",
        "region-outside" => "The focus region is outside of the picture",
        "region-too-small" => "The focus region is too small",
        _ => "The colours of this camera are not known",
    }
    .to_owned()
}

/// Copy the whole frames of interrupted recordings in the folder for recordings into new files.
async fn recover(app: &App, request: &Request) -> Result<Response> {
    app.ensure_not_recording()?;
    let host = &request.host;
    let (chosen, folders) = (
        options(host)?.output_folder,
        folders(host, &Computer::read(host).await),
    );
    let work = move || -> Result<Value> {
        let folder = paths::resolve(&chosen, &folders)?.folder;
        let (mut saved, mut failed) = (Vec::new(), Vec::new());
        for entry in std::fs::read_dir(&folder)? {
            let source = entry?.path();
            let name = source
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let Some(stem) = name
                .strip_suffix(".ser.partial")
                .filter(|stem| !stem.ends_with("_recovered"))
            else {
                continue;
            };
            let target = folder.join(format!("{stem}_recovered.ser"));
            if target.exists() {
                continue;
            }
            match ser::recover(&source, &target) {
                Ok(done) => saved.push(json!({ "path": target, "frames": done.frames, "discardedBytes": done.discarded })),
                Err(error) => failed.push(json!({ "file": name, "reason": error.reason, "text": error.message })),
            }
        }
        Ok(json!({ "folder": Path::new(&folder), "saved": saved, "failed": failed }))
    };
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|error| CaptureError::new("io-error", error.to_string()))?
        .map(|value| Response::json(&value))
}
