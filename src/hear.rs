//! Microphone to text. Whisper runs on this Mac, so recordings never leave it.

use crate::memory;
use objc2::{AnyThread, rc::Retained, runtime::AnyObject};
use objc2_avf_audio::{
    AVAudioRecorder, AVFormatIDKey, AVLinearPCMBitDepthKey, AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    process::Command,
};

const WHISPER: &str = "/opt/homebrew/bin/whisper-cli";
/// Average level in dBFS that counts as someone talking.
const VOICE: f32 = -45.0;

pub struct Mic {
    recorder: Retained<AVAudioRecorder>,
    file: PathBuf,
    loud: Cell<u32>,
    max: Cell<f32>,
}

impl Mic {
    pub fn start() -> Result<Mic, String> {
        let file = std::env::temp_dir().join(format!("jhon-{}.wav", std::process::id()));
        let number = |n: i32| -> Retained<AnyObject> { NSNumber::new_i32(n).into() };
        let recorder = unsafe {
            let keys = [
                AVFormatIDKey,
                AVSampleRateKey,
                AVNumberOfChannelsKey,
                AVLinearPCMBitDepthKey,
            ]
            .map(|k| k.expect("audio setting key"));
            let lpcm = i32::from_be_bytes(*b"lpcm");
            let vals = [number(lpcm), number(16_000), number(1), number(16)];
            let settings = NSDictionary::from_retained_objects(&keys, &vals);
            let url = NSURL::fileURLWithPath(&NSString::from_str(&file.to_string_lossy()));
            AVAudioRecorder::initWithURL_settings_error(AVAudioRecorder::alloc(), &url, &settings)
                .map_err(|e| format!("Mikrofon: {}", e.localizedDescription()))?
        };
        unsafe {
            recorder.setMeteringEnabled(true);
            if !recorder.record() {
                return Err("Mikrofon tidak bisa dibuka".into());
            }
        }
        Ok(Mic {
            recorder,
            file,
            loud: Cell::new(0),
            max: Cell::new(-160.0),
        })
    }

    /// Current level in dBFS, and whether that is someone talking.
    pub fn level(&self) -> (f32, bool) {
        let level = unsafe {
            self.recorder.updateMeters();
            self.recorder.averagePowerForChannel(0)
        };
        let talking = level > VOICE;
        self.loud.set(self.loud.get() + talking as u32);
        self.max.set(self.max.get().max(level));
        (level, talking)
    }

    /// Closes the microphone. None when nobody spoke, because Whisper invents words for silence.
    pub fn finish(&self) -> Option<PathBuf> {
        unsafe { self.recorder.stop() };
        eprintln!(
            "mic: max {:.0} dB, {} loud ticks",
            self.max.get(),
            self.loud.get()
        );
        (self.loud.get() >= 2).then(|| self.file.clone())
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        unsafe { self.recorder.stop() };
        let _ = std::fs::remove_file(&self.file);
    }
}

/// Takes about a second, so not for the main thread.
pub fn transcribe(file: &Path) -> Result<String, String> {
    let model = std::env::home_dir().unwrap_or_default();
    let model = model.join("Library/Application Support/Jhon/whisper.bin");
    if !Path::new(WHISPER).exists() || !model.exists() {
        return Err("Whisper belum terpasang, lihat docs/CONTEXT.md".into());
    }
    // Whisper copies the spelling of names it sees here.
    let names: String = memory::words().join(", ").chars().take(600).collect();
    let prompt = format!(
        "Joan ngomong ke Jhon, asisten di Mac. Nama dan istilah: {names}, repo, WhatsApp, YouTube."
    );
    let o = Command::new(WHISPER)
        .args(["-l", "id", "-nt", "-np", "-sns", "--prompt", &prompt, "-m"])
        .arg(model)
        .arg("-f")
        .arg(file)
        .output()
        .map_err(|e| format!("Whisper: {e}"))?;
    if !o.status.success() {
        let why = String::from_utf8_lossy(&o.stderr);
        return Err(format!(
            "Whisper gagal: {}",
            why.lines().last().unwrap_or("")
        ));
    }
    let text = String::from_utf8_lossy(&o.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.chars().any(char::is_alphanumeric) {
        Ok(text)
    } else {
        Err("Tidak ada ucapan yang terdengar".into())
    }
}
