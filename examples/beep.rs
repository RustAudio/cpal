//! Outputs a continuous 440hz sine wave to the default output device for 3s.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::Error;

const TONE_FREQ: f32 = 440.0;
const AMPLITUDE: f32 = 0.2;

fn main() -> Result<(), Error> {
    let host = cpal::default_host();

    let device = host.default_output_device().expect("No default output device");
    let config = device.default_output_config()?;

    let channels = config.channels() as usize;
    let step = TONE_FREQ / config.sample_rate() as f32;
    let mut phase = 0.0_f32;

    let stream = device.build_output_stream(
        config.into(),
        move |data: &mut [f32], _info| {
            for frame in data.chunks_mut(channels) {
                let sample = (phase * std::f32::consts::TAU).sin() * AMPLITUDE;
                frame.fill(sample);
                phase += step;
                phase %= 1.0; // prevent float imprecision from endless growth
            }
        },
        |error| {
            eprintln!("An error occurred mid stream: {error}")
        },
        None,
    )?;

    stream.start()?;
    std::thread::sleep(std::time::Duration::from_secs(3));
    stream.stop(None)?;

    Ok(())
}