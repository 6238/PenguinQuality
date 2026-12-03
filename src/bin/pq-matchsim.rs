//! PQ Match Simulator — a fake SystemCore that plays past Matches into Penguin Quality.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() -> eframe::Result {
    penguin_quality::matchsim::run()
}
