// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors

//! Lucky imaging for Ferrosky: records short exposures of the Moon, the Sun and the planets as video.

mod app;
mod avi;
mod clock;
mod disk;
mod engine;
mod error;
mod finder;
mod focus;
mod frame;
mod histogram;
mod paths;
mod preview;
mod routes;
mod ser;
mod settings;
mod sidecar;
mod source;
mod step;
#[cfg(test)]
mod testing;
mod writer;

use app::App;
use ferrosky_plugin::Plugin;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::new()?;
    let (start, step, routes) = (app.clone(), app.clone(), app);
    Plugin::new(env!("CARGO_PKG_VERSION"))
        .settings()
        .instruction("record-video", move |call| step::record(step.clone(), call))
        .route("/", move |request| routes::answer(routes.clone(), request))
        .panel("recording")
        .panel("focus")
        .on_start(move |host| start.clone().run(host))
        .run()
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::settings::{AS_BEFORE, Options, SIZES, WHOLE_SENSOR};
    use ferrosky_plugin_meta::PluginManifest;

    #[test]
    fn the_manifest_is_valid_and_agrees_with_the_code() {
        let text = include_str!("../plugin.toml");
        let manifest = PluginManifest::parse(text).unwrap();
        manifest.validate().unwrap();
        assert_eq!(manifest.version, env!("CARGO_PKG_VERSION"));
        // Defaults stand in the manifest for the forms and in the code for a missing section.
        let manifest = serde_json::to_value(&manifest).unwrap();
        let fields = manifest["extensions"]["settings"]["schema"]["properties"]
            .as_object()
            .unwrap();
        let defaults = fields
            .iter()
            .map(|(name, field)| (name.clone(), field["default"].clone()));
        let options = Options::from_value(&serde_json::Value::Object(defaults.collect())).unwrap();
        assert_eq!(options, Options::default());
        // The form offers the sizes that the search for the planet uses.
        let sizes = SIZES.map(|(width, height)| format!("{width} x {height}"));
        let mut regions = vec![AS_BEFORE.to_owned(), WHOLE_SENSOR.to_owned()];
        regions.extend(sizes);
        let panel = manifest["extensions"]["panels"][0]["items"].as_array();
        let offered = panel
            .unwrap()
            .iter()
            .find_map(|item| item["schema"]["properties"]["region"]["enum"].as_array());
        assert_eq!(
            offered,
            Some(&regions.into_iter().map(Into::into).collect())
        );
    }
}
