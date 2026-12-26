// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors

//! The step for sequences.

use crate::app::App;
use crate::settings::{CaptureSettings, RecordingRequest, object, overlay};
use crate::source::Source;
use ferrosky_plugin::{Failure, Instruction};
use serde_json::{Value, json};
use std::time::Duration;

/// Record a video with the camera of Ferrosky; the practice scene has no place in a sequence.
///
/// # Errors
/// The recording did not start, failed, has no frame, or the user stopped it.
pub async fn record(app: App, call: Instruction) -> Result<Value, Failure> {
    // With the token this function is not dropped, so the file is always completed.
    let cancelled = call.cancelled();
    let settings = serde_json::to_vec(&call.settings)?;
    // What a step does must not depend on what somebody tried in the panel.
    let capture = overlay(&CaptureSettings::default(), &settings)?;
    let mut request: RecordingRequest = serde_json::from_value(object(&settings)?)?;
    request.target = name(&call.context["target"]);
    request.filter = name(&call.context["filter"]);
    if request.frame_limit().is_none() && request.time_limit().is_none() {
        return Err(Failure::new(
            "Set a duration or a number of frames for the video.",
        ));
    }
    app.focus.ensure_idle()?;
    app.ensure_not_recording()?;
    let source = Source::Camera(call.host.clone());
    let capture = if call.settings["findPlanet"] == true {
        call.progress(Some(0.0), "Looking for the planet");
        let found = app.locate(&call.host, &source, &capture).await;
        if found.is_err() {
            app.engine.stop("cancelled").await;
        }
        found?
    } else {
        capture
    };
    call.progress(Some(0.0), "The camera is starting");
    app.start_recording(&call.host, &source, capture, request)
        .await?;
    loop {
        tokio::select! {
            () = cancelled.cancelled() => {
                app.engine.stop("cancelled").await;
                return Err(Failure::new(format!("Stopped. {}", app.engine.status().text)));
            }
            () = app.engine.finished() => break,
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let status = app.engine.status();
        call.progress(status.progress, status.text);
    }
    let status = app.engine.status();
    call.progress(Some(1.0), status.text.as_str());
    let complete = matches!(status.stop_reason, Some("frame-limit" | "duration-limit"));
    if status.error.is_some() || !complete || status.written_frames == 0 {
        let why = match status.written_frames {
            0 if status.error.is_none() => {
                "The camera delivered no frame. Is the exposure longer than the video?".to_owned()
            }
            _ => status.text,
        };
        return Err(Failure::new(why));
    }
    Ok(json!({
        "path": status.path,
        "frames": status.written_frames,
        "lost": status.dropped_frames,
        "seconds": status.elapsed_seconds,
    }))
}

/// The context has a name, or an object with a name.
fn name(value: &Value) -> String {
    value
        .as_str()
        .or(value["name"].as_str())
        .unwrap_or_default()
        .to_owned()
}
