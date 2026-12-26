// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors
// Copyright (c) 2026 Christian Wöhrle (PINS LuckyCapture)
// Ported-From: pins.LuckyCapture@0d5c5ad34c894a7a6fb4c5a749990eb62bebafb1 src/PINS.LuckyCapture/OutputPaths.cs

//! Where recordings go, and how they are called.

use crate::error::{CaptureError, Result};
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Folders below which drives are mounted that can be pulled out.
const REMOVABLE: [&str; 3] = ["/media", "/mnt", "/run/media"];
/// Longest file name without extension.
const MAX_NAME: usize = 180;

/// The folder for recordings, and why it is not the wanted one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Output {
    /// The folder that is used.
    pub folder: PathBuf,
    /// The folder from the settings.
    pub requested: Option<PathBuf>,
    /// Why that one is not used: `missing`, `not-mounted` or `not-writable`.
    pub fallback: Option<&'static str>,
}

/// Find the folder for recordings. A chosen folder must exist and is never created: a drive that was
/// pulled out must not become a folder on the system disk. Otherwise the first usable default is
/// taken, and created when needed.
///
/// # Errors
/// The chosen folder is no absolute path, or no folder can be written to.
pub fn resolve(chosen: &str, defaults: &[PathBuf]) -> Result<Output> {
    resolve_with(chosen, defaults, writable)
}

fn resolve_with(
    chosen: &str,
    defaults: &[PathBuf],
    writable: impl Fn(&Path) -> bool,
) -> Result<Output> {
    let chosen = chosen.trim();
    let requested = (!chosen.is_empty()).then(|| PathBuf::from(chosen));
    let mut fallback = None;
    if let Some(folder) = &requested {
        if !folder.is_absolute() {
            return Err(CaptureError::new(
                "invalid-folder",
                "The folder for recordings must be a full path on the computer with Ferrosky.",
            ));
        }
        fallback = if !folder.is_dir() {
            Some("missing")
        } else if unmounted(folder, mount_point(folder).as_deref()) {
            Some("not-mounted")
        } else if writable(folder) {
            None
        } else {
            Some("not-writable")
        };
        if fallback.is_none() {
            return Ok(Output {
                folder: folder.clone(),
                requested,
                fallback,
            });
        }
    }
    let usable = defaults.iter().find(|folder| {
        folder.is_absolute()
            && !unmounted(folder, mount_point(folder).as_deref())
            && fs::create_dir_all(folder).is_ok()
            && writable(folder)
    });
    match usable {
        Some(folder) => Ok(Output {
            folder: folder.clone(),
            requested,
            fallback,
        }),
        None => Err(CaptureError::new(
            "output-unavailable",
            "No folder for recordings can be written to. Choose another one in the settings.",
        )),
    }
}

/// Whether `folder` is what is left of a drive that is not there: below the folders for such
/// drives, but on a file system that is mounted elsewhere.
fn unmounted(folder: &Path, mount: Option<&Path>) -> bool {
    let removable = |path: &Path| {
        REMOVABLE
            .iter()
            .any(|root| path.starts_with(root) && path != Path::new(root))
    };
    removable(folder) && !mount.is_some_and(removable)
}

/// The top of the file system that holds `folder` or its nearest parent that exists.
#[cfg(unix)]
fn mount_point(folder: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mut path = folder
        .ancestors()
        .find(|path| path.exists())?
        .canonicalize()
        .ok()?;
    let device = path.metadata().ok()?.dev();
    while let Some(parent) = path.parent() {
        if parent.metadata().ok()?.dev() != device {
            break;
        }
        path = parent.to_owned();
    }
    Some(path)
}

/// Windows gives every drive a letter, so a missing drive is a missing folder.
#[cfg(not(unix))]
fn mount_point(_folder: &Path) -> Option<PathBuf> {
    None
}

/// Try to write a file.
fn writable(folder: &Path) -> bool {
    let probe = folder.join(format!(".lucky-imaging-test-{}", std::process::id()));
    let made = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    made && fs::remove_file(probe).is_ok()
}

/// What a file name can contain.
#[derive(Clone, Debug, Default)]
pub struct Names {
    /// Name of the camera.
    pub camera: String,
    /// Name of the target.
    pub target: String,
    /// Name of the filter.
    pub filter: String,
}

/// An unused path in `folder` for a file that is being written: `{date}`, `{time}`, `{camera}`,
/// `{target}`, `{filter}`, `{format}` and `{sequence}` of the template are filled in, and
/// `.partial` stays at the end until the file is complete.
///
/// # Errors
/// The template is wrong.
pub fn partial(folder: &Path, template: &str, names: &Names, format: &str) -> Result<PathBuf> {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1;
    let now = jiff::ZonedDateTime::now();
    let fill = |token: &str| {
        Some(match token {
            "date" => now.strftime("%Y%m%d").to_string(),
            "time" => now.strftime("%H%M%S").to_string(),
            "camera" => names.camera.clone(),
            "target" => names.target.clone(),
            "filter" => names.filter.clone(),
            "format" => format.to_owned(),
            "sequence" => format!("{sequence:04}"),
            _ => return None,
        })
    };
    let name = file_name(template, fill)?;
    for suffix in 0..1000 {
        let suffix = if suffix == 0 {
            String::new()
        } else {
            format!("_{suffix:03}")
        };
        let file = folder.join(format!("{name}{suffix}.{format}"));
        let partial = folder.join(format!("{name}{suffix}.{format}.partial"));
        if !file.exists() && !partial.exists() {
            return Ok(partial);
        }
    }
    Err(CaptureError::new(
        "output-exists",
        "The folder has too many files with this name.",
    ))
}

/// Refuse a template that would fail when a recording starts.
///
/// # Errors
/// It has an unknown token or separators of folders.
pub fn check_template(template: &str) -> Result<()> {
    let known = [
        "date", "time", "camera", "target", "filter", "format", "sequence",
    ];
    file_name(template, |token| known.contains(&token).then(String::new)).map(|_| ())
}

fn file_name(template: &str, fill: impl Fn(&str) -> Option<String>) -> Result<String> {
    let invalid = |text: &str| CaptureError::new("invalid-file-name", text);
    if template.is_empty() || template.len() > 256 || template.contains(['/', '\\']) {
        return Err(invalid(
            "The file name must have 1 to 256 characters and no folder.",
        ));
    }
    let mut name = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| invalid("The file name has a { without a }."))?;
        let token = &rest[start + 1..start + end];
        let value = fill(token).ok_or_else(|| {
            invalid(&format!(
                "The file name cannot contain {{{token}}}. Possible are {{date}}, {{time}}, \
                 {{camera}}, {{target}}, {{filter}}, {{format}} and {{sequence}}."
            ))
        })?;
        name.push_str(&rest[..start]);
        name.push_str(&clean(&value));
        rest = &rest[start + end + 1..];
    }
    if rest.contains('}') {
        return Err(invalid("The file name has a } without a {."));
    }
    name.push_str(rest);
    let name: String = clean(&name).chars().take(MAX_NAME).collect();
    // Without a target or filter there would be several separators in a row.
    let parts: Vec<&str> = name.split('_').filter(|part| !part.is_empty()).collect();
    Ok(if parts.is_empty() {
        "capture".to_owned()
    } else {
        parts.join("_")
    })
}

/// Only characters that every file system takes.
fn clean(text: &str) -> String {
    let safe = |c: char| {
        if c.is_alphanumeric() || "-_.".contains(c) {
            c
        } else {
            '_'
        }
    };
    text.chars()
        .map(safe)
        .collect::<String>()
        .trim_matches(['.', '_'])
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Folder;

    fn text(path: &Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn a_chosen_folder_is_used_and_defaults_are_not_created() {
        let root = Folder::new();
        let default = root.join("default");
        let output = resolve(text(root.path()), std::slice::from_ref(&default)).unwrap();
        assert_eq!(
            (output.folder.as_path(), output.fallback),
            (root.path(), None)
        );
        assert!(!default.exists());
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            0,
            "the test file is gone"
        );
    }

    #[test]
    fn a_missing_folder_is_never_created() {
        let root = Folder::new();
        let (chosen, default) = (root.join("stick").join("moon"), root.join("images"));
        let output = resolve(text(&chosen), std::slice::from_ref(&default)).unwrap();
        assert_eq!(
            output,
            Output {
                folder: default.clone(),
                requested: Some(chosen.clone()),
                fallback: Some("missing"),
            }
        );
        assert!(!chosen.exists() && default.is_dir());
        assert_eq!(resolve(" ", &[default]).unwrap().requested, None);
    }

    #[test]
    fn left_over_mount_points_are_found() {
        for (folder, mount, expected) in [
            ("/media/pi/STICK/Lucky", Some("/"), true),
            ("/media/pi/STICK/Lucky", None, true),
            ("/mnt/usb", Some("/home"), true),
            ("/media/pi/STICK/Lucky", Some("/media/pi/STICK"), false),
            ("/home/pi/Captures", Some("/"), false),
            ("/mediathek", Some("/"), false),
        ] {
            assert_eq!(
                unmounted(Path::new(folder), mount.map(Path::new)),
                expected,
                "{folder}"
            );
        }
    }

    #[test]
    fn folders_without_write_access_are_skipped() {
        let root = Folder::new();
        let (broken, good) = (root.join("broken"), root.join("good"));
        let defaults = [PathBuf::from("relative"), broken.clone(), good.clone()];
        let allowed = |folder: &Path| folder == good;
        let output = resolve_with(text(root.path()), &defaults, allowed).unwrap();
        assert_eq!(
            (output.folder, output.fallback),
            (good.clone(), Some("not-writable"))
        );
        let error = resolve_with(text(root.path()), &defaults, |_| false).unwrap_err();
        assert_eq!(error.reason, "output-unavailable");
        assert_eq!(
            resolve("relative/folder", &[good]).unwrap_err().reason,
            "invalid-folder"
        );
        assert!(!writable(&root.join("gone")));
    }

    #[test]
    fn file_names_are_safe_and_unused() {
        let root = Folder::new();
        let names = Names {
            camera: "ZWO ASI 585/MC".to_owned(),
            target: "../Jupiter".to_owned(),
            filter: String::new(),
        };
        let make = || partial(root.path(), "{target}_{filter}_{camera}", &names, "ser").unwrap();
        let first = make();
        assert_eq!(first, root.join("Jupiter_ZWO_ASI_585_MC.ser.partial"));
        fs::write(&first, "").unwrap();
        assert_eq!(make(), root.join("Jupiter_ZWO_ASI_585_MC_001.ser.partial"));
        fs::write(root.join("Jupiter_ZWO_ASI_585_MC_001.ser"), "").unwrap();
        assert_eq!(make(), root.join("Jupiter_ZWO_ASI_585_MC_002.ser.partial"));
        for wrong in [
            "",
            "a/b",
            "a\\b",
            "{unknown}",
            "{date",
            "date}",
            &"x".repeat(257),
        ] {
            assert_eq!(
                check_template(wrong).unwrap_err().reason,
                "invalid-file-name",
                "{wrong}"
            );
        }
        assert!(check_template("{date}_{time}_{target}_{camera}_{sequence}").is_ok());
        let long = partial(root.path(), &"x".repeat(250), &names, "ser").unwrap();
        assert_eq!(
            long.file_name().unwrap().len(),
            MAX_NAME + ".ser.partial".len()
        );
    }
}
