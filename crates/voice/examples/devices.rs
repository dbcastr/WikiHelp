//! Lists microphones and Vulkan GPUs without opening any device.
//!
//! cargo run -p voice --example devices

fn main() {
    voice::silence_native_logs();
    match voice::list_microphones() {
        Ok(mics) => {
            println!("Microphones ({}):", mics.len());
            for m in mics {
                println!("  {m}");
            }
        }
        Err(e) => println!("Microphones: error: {e}"),
    }
    println!(
        "Default microphone: {}",
        voice::default_microphone().as_deref().unwrap_or("(none)")
    );
    match voice::MicRecorder::new(None) {
        Ok(rec) => {
            let (rate, channels, format) = rec.device_format();
            println!("Default format: {rate} Hz, {channels} ch, {format}");
        }
        Err(e) => println!("Default format: error: {e}"),
    }
    let gpus = voice::gpus();
    println!("Vulkan GPUs ({}):", gpus.len());
    for g in &gpus {
        println!("  {} ({} MiB)", g.name, g.vram_bytes / (1024 * 1024));
    }
    let offered: Vec<_> = voice::offered_models().iter().map(|m| m.name()).collect();
    println!("Models offered: {}", offered.join(", "));
}
