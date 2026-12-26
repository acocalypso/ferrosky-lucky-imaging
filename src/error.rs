// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/CameraContracts.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/LuckyCaptureApi.cs

//! What can go wrong, with a stable reason for programs and a text for people.

use ferrosky_plugin::Response;
use serde_json::json;

/// An error with a stable reason.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct CaptureError {
    /// Stable id, for example `disk-space-low`.
    pub reason: &'static str,
    /// Text for the user.
    pub message: String,
}

/// Result of this plugin.
pub type Result<T> = std::result::Result<T, CaptureError>;

impl CaptureError {
    /// An error with this reason and text.
    pub fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    /// The camera changed the shape of its frames in the middle of a recording.
    pub fn layout_changed() -> Self {
        Self::new(
            "frame-layout-changed",
            "The camera changed the size or the format of its frames during the recording.",
        )
    }

    fn status(&self) -> u16 {
        match self.reason {
            reason if reason.ends_with("-busy") => 409,
            reason if reason.ends_with("-unavailable") => 404,
            _ => 400,
        }
    }
}

impl From<std::io::Error> for CaptureError {
    fn from(error: std::io::Error) -> Self {
        Self::new("io-error", error.to_string())
    }
}

impl From<serde_json::Error> for CaptureError {
    fn from(error: serde_json::Error) -> Self {
        Self::new("invalid-input", error.to_string())
    }
}

impl From<CaptureError> for Response {
    fn from(error: CaptureError) -> Self {
        let status = error.status();
        let body = json!({
            "status": status,
            "title": "Lucky imaging",
            "detail": error.message,
            "reason": error.reason,
        });
        Self {
            status,
            ..Self::new("application/problem+json", body.to_string().into_bytes())
        }
    }
}
