#[cfg(target_os = "windows")]
pub mod wasapi_exclusive;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputFormatOption {
    pub sample_rate: u32,
    pub bits_per_sample: u16,
    pub channels: u16,
    pub label: String,
    pub is_native: bool,
}

/// Enumerate candidate exclusive-mode formats for the specified output device.
/// On non-Windows platforms returns an empty list (shared-mode CoreAudio/ALSA handles device rates).
pub fn list_exclusive_formats(output_device: Option<&str>) -> Vec<OutputFormatOption> {
    #[cfg(target_os = "windows")]
    {
        wasapi_exclusive::list_supported_formats(output_device)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = output_device;
        Vec::new()
    }
}
