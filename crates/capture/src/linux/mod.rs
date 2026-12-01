mod apps;
mod audio;
mod egl;
mod syncobj;
mod video;

pub use apps::{
    SharedWindow, add_media_titles, shared_window, title_match_pids, window_audio_pids,
    window_process_pids,
};
pub use audio::{
    AudioCapture, capture_all_audio_except, capture_app_audio, capture_apps_audio, list_audio_apps,
    playing_audio_apps,
};
pub use video::{Capture, pick, set_gpu_capture};
