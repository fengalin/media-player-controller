pub mod bytes;

pub mod ctrl_surf;
pub use ctrl_surf::ControlSurface;

pub mod midi;
pub mod mpris;
mod ui;

const APP_NAME: &str = "Media Player Controller";

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "media-player-controller",
        options,
        Box::new(|cc| Ok(Box::new(ui::App::new(APP_NAME, cc)))),
    )
}
