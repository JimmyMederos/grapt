// Copyright 2025 OpenAI.
// SPDX-License-Identifier: Apache-2.0
use std::borrow::Cow;

use crate::path_display::failure_text;

#[test]
fn device_paths_are_simplified_only_in_the_display_copy() {
    let original = r"outside \\?\C:\work; remote \\?\UNC\server\share\file";
    assert_eq!(
        failure_text(original),
        r"outside C:\work; remote \\server\share\file"
    );
    assert!(original.contains(r"\\?\"));
    assert!(matches!(
        failure_text(r"C:\work /mnt/work"),
        Cow::Borrowed(_)
    ));
}
