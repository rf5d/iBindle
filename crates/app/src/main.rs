// SPDX-License-Identifier: GPL-3.0-or-later
//! iBindle: backup app for macOS (main window + menu bar icon).

#[cfg(target_os = "macos")]
mod restore;
#[cfg(target_os = "macos")]
mod settings;
#[cfg(target_os = "macos")]
mod state;
#[cfg(target_os = "macos")]
mod ui;
#[cfg(target_os = "macos")]
mod window;

#[cfg(target_os = "macos")]
fn main() {
    ui::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("The iBindle app runs on macOS only; use the `ibindle` command-line tool here.");
    std::process::exit(1);
}
