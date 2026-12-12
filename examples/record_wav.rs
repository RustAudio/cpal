//! Records ~3s from the default input device to `recorded.wav`.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

const PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/recorded.wav");

use anyhow::Context;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::{sync::mpsc, thread, time::Duration};

fn main() -> anyhow::Result<()> {
    let device = cpal::default_host()
        .default_input_device()
        .context("no input device")?;
    let config = device.default_input_config()?;

    let spec = hound::WavSpec {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        bits_per_sample: 32,
        sample_format: hound::SampleFormat::Float,
    };

    // The audio callback just sends chunks of samples. For only ~3 of audio this is fine, and we'll write them afterwards.
    let (tx, rx) = mpsc::channel();

    let stream = device.build_input_stream(
        config.into(),
        move |data: &[f32], _: &_| {
            tx.send(data.to_vec()).ok();
        },
        |err| {
            eprintln!("An error occured mid stream: {err}")
        },
        None,
    )?;

    stream.play()?;
    thread::sleep(Duration::from_secs(3));
    drop(stream); // stops recording

    let mut writer = hound::WavWriter::create(PATH, spec)?;
    for sample in rx.try_iter().flatten() {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;

    Ok(())
}