// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusActuator.cs
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/FocusContracts.cs

//! The focuser: the one of Ferrosky or the one of the practice scene.

use crate::error::{CaptureError, Result};
use crate::focus::practice::{Fault, Practice, TRAVEL};
use ferrosky_plugin::proto::device::FocuserStateDto;
use ferrosky_plugin::{ApiError, Host};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// What a focuser says about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    /// Whether it can be used.
    pub connected: bool,
    /// Name.
    pub name: String,
    /// Position in steps.
    pub position: i64,
    /// Whether it moves.
    pub moving: bool,
    /// Last position, if known.
    pub maximum: Option<i64>,
    /// Whether something real moves.
    pub real: bool,
}

/// Moves the focus.
#[derive(Clone, Debug)]
pub enum Focuser {
    /// The focuser of Ferrosky.
    Real(Host),
    /// The one of the practice scene.
    Practice(Practice),
    /// One of the tests that behaves like a real one.
    #[cfg(test)]
    Fake(std::sync::Arc<crate::focus::tests::FakeFocuser>),
}

fn failed(error: &ApiError) -> CaptureError {
    CaptureError::new(
        "focuser-error",
        format!("The focuser does not answer as expected: {error}"),
    )
}

impl Focuser {
    /// Ask the focuser.
    ///
    /// # Errors
    /// Ferrosky does not answer.
    pub async fn read(&self) -> Result<Device> {
        match self {
            Self::Real(host) => {
                let state: FocuserStateDto = host
                    .api()
                    .get("/devices/focuser")
                    .await
                    .map_err(|error| failed(&error))?;
                let Some(status) = state.status.filter(|_| state.connected) else {
                    return Ok(Device {
                        real: true,
                        ..Device::default()
                    });
                };
                Ok(Device {
                    connected: true,
                    name: state
                        .device
                        .map_or("Focuser".to_owned(), |device| device.display_name),
                    position: status.position,
                    moving: status.moving,
                    maximum: (status.max_step > 0).then_some(status.max_step),
                    real: true,
                })
            }
            Self::Practice(practice) => Ok(Device {
                connected: practice.settings().fault != Fault::Disconnect,
                name: "Practice focuser".to_owned(),
                position: practice.motor.position(),
                moving: practice.motor.moving(),
                maximum: Some(TRAVEL),
                real: false,
            }),
            #[cfg(test)]
            Self::Fake(focuser) => Ok(focuser.read()),
        }
    }

    /// Whether a sequence runs, which may move the focuser itself.
    pub async fn sequence_runs(&self) -> bool {
        let Self::Real(host) = self else { return false };
        let state: Value = host.api().get("/sequencer/state").await.unwrap_or_default();
        state["status"] == "running"
    }

    /// Move to `target` and check that it arrived. Cancelling stops this move.
    ///
    /// # Errors
    /// It did not arrive, or was cancelled.
    pub async fn move_to(&self, target: i64, cancel: &CancellationToken) -> Result<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                self.halt().await;
                return Err(cancelled());
            }
            moved = self.go(target) => moved?,
        }
        let after = self.read().await?;
        if !after.connected {
            return Err(disconnected());
        }
        if after.position != target || after.moving {
            return Err(CaptureError::new(
                "focuser-position",
                format!(
                    "The focuser stands at {} and not at {target}.",
                    after.position
                ),
            ));
        }
        Ok(())
    }

    async fn go(&self, target: i64) -> Result<()> {
        match self {
            Self::Real(host) => {
                let moved = host
                    .api()
                    .run("/devices/focuser/move", &json!({ "position": target }))
                    .await;
                moved.map(|_| ()).map_err(|error| failed(&error))
            }
            Self::Practice(practice) => {
                practice
                    .motor
                    .move_to(target, practice.settings().fault)
                    .await
            }
            #[cfg(test)]
            Self::Fake(focuser) => focuser.go(target).await,
        }
    }

    async fn halt(&self) {
        match self {
            Self::Real(host) => {
                if let Err(error) = host
                    .api()
                    .post::<Value>("/devices/focuser/halt", &json!({}))
                    .await
                {
                    eprintln!("the focuser was not stopped: {error}");
                }
            }
            Self::Practice(_) => {}
            #[cfg(test)]
            Self::Fake(focuser) => focuser.halt(),
        }
    }
}

/// The user stopped it.
pub fn cancelled() -> CaptureError {
    CaptureError::new("cancelled", "Stopped.")
}

/// There is no focuser.
pub fn disconnected() -> CaptureError {
    CaptureError::new(
        "focuser-disconnected",
        "Connect a focuser in Ferrosky first.",
    )
}
