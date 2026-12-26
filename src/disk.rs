// SPDX-License-Identifier: MPL-2.0
// Copyright (c) 2026 Christian Wöhrle and the Ferrosky Lucky Imaging contributors

//! Free space.

use std::io;
use std::path::Path;

/// Bytes that a user without special rights can still write into this folder.
///
/// # Errors
/// The folder does not exist.
pub fn free(folder: &Path) -> io::Result<u64> {
    fs4::available_space(folder)
}
