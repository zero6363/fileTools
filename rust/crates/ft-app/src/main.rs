#![windows_subsystem = "windows"]

use std::path::{Path, PathBuf};

slint::include_modules!();

fn has_ffmpeg_pair(dir: &Path) -> bool {
    dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file()
}

fn ffmpeg_ready() -> bool {
    let roots: Vec<PathBuf> = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .map(|dir| vec![dir.clone(), dir.join("bin").join("ffmpeg")])
        .unwrap_or_default();

    if roots.iter().any(|dir| has_ffmpeg_pair(dir)) {
        return true;
    }

    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).any(|dir| has_ffmpeg_pair(&dir)))
        .unwrap_or(false)
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_ffmpeg_ready(ffmpeg_ready());
    ui.run()?;
    Ok(())
}
