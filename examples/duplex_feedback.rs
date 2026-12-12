//! Feeds the input stream directly back into the output stream, from a single duplex callback.
//!
//! A duplex stream drives both directions from one device callback on one clock, so neither the
//! ring buffer nor the delay is needed. It requires a device that [`DeviceTrait::supports_duplex`].
//!
//! Where a platform exposes no natively duplex device, you may be able to compose one on the
//! system: using an Aggregate Device on macOS (with Audio MIDI Setup), or an `asym` PCM in
//! `~/.asoundrc` on ALSA.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

fn main() -> Result<(), cpal::Error> {
    let host = cpal::default_host();

    let device = host
        .devices()?
        .find(|dev| dev.supports_duplex())
        .expect("No duplex devices");

    let config = device.default_duplex_config()?;

    let input_channels = config.input_channels as usize;
    let output_channels = config.output_channels as usize;
    let shared_channels = input_channels.min(output_channels);

    let stream = device.build_duplex_stream(
        config.into(),
        move |input: &[f32], output: &mut [f32], _info| {
            for (captured, rendered) in input
                .chunks(input_channels)
                .zip(output.chunks_mut(output_channels))
            {
                rendered[..shared_channels].copy_from_slice(&captured[..shared_channels]);
            }
        },
        |err| {
            eprintln!("An error occured mid stream: {err}")
        },
        None,
    )?;

    stream.start()?;

    std::thread::sleep(std::time::Duration::from_secs(10));
    stream.stop(None)?;

    Ok(())
}