//! Records ~3s from the default input device to `recorded.wav`.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{Arc, Mutex};

const PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/recorded.wav");
const RECORDING_DUR: u64 = 3;

fn main() -> anyhow::Result<()> {
    let host = cpal::default_host();

    let device = host
        .default_input_device()
        .expect("no default input device");
    let config = device.default_input_config()?;

    let spec = hound::WavSpec {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };

    let capacity =
        config.sample_rate() as usize * config.channels() as usize * RECORDING_DUR as usize;
    let buffer = Arc::new(Mutex::new(Vec::<f32>::with_capacity(capacity)));
    let sink = Arc::clone(&buffer);

    let stream = device.build_input_stream(
        config.into(),
        move |data: &[f32], _info| {
            // Locking inside an audio callback is bad practise, it is only done here for the simplicity
            // of the example, with the knowledge that there will be no lock contention. In production code,
            // please use a contention free ring buffer.
            sink.lock().unwrap().extend_from_slice(data);
        },
        |err| eprintln!("An error occured mid stream: {err}"),
        None,
    )?;

    stream.start()?;
    std::thread::sleep(std::time::Duration::from_secs(RECORDING_DUR));
    stream.stop(None)?;

    let samples = buffer.lock().unwrap();
    let mut writer = hound::WavWriter::create(PATH, spec)?;
    for sample in samples.iter().copied() {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;

    Ok(())
}
