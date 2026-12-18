//! Enumerates all available audio hosts, devices, and their supported configurations.
//!
//! This example demonstrates:
//! - Querying available audio hosts on the system
//! - Enumerating all audio devices for each host
//! - Retrieving device IDs for persistent identification
//! - Getting device descriptions with metadata
//! - Listing supported input and output stream configurations

use cpal::traits::{DeviceTrait, HostTrait};

fn main() -> Result<(), cpal::Error> {
    // To print raw ALSA errors to stderr during enumeration, comment out the line below:
    #[cfg(target_os = "linux")]
    let _silence_alsa_errors =
        alsa::Output::local_error_handler().expect("Failed to supress errors");

    println!("Supported hosts:\n  {:?}", cpal::ALL_HOSTS);
    println!("Available hosts:\n  {:?}\n", cpal::available_hosts());

    for host_id in cpal::available_hosts() {
        let host = cpal::host_from_id(host_id)?;
        println!("Host: {}", host_id.name());

        let default_in = host.default_input_device().and_then(|d| d.id().ok());
        let default_out = host.default_output_device().and_then(|d| d.id().ok());
        println!("  default input:  {default_in:?}");
        println!("  default output: {default_out:?}");

        for (i, device) in host.devices()?.enumerate() {
            println!("  device {}", i + 1);
            print_device(&device);
        }
    }

    Ok(())
}

fn print_device(device: &cpal::Device) {
    let id = device.id().map_or("unknown id".into(), |id| id.to_string());

    match device.description() {
        Ok(desc) => println!("    {id} ({desc})"),
        Err(_) => println!("    {id}"),
    }

    if let Ok(cfg) = device.default_input_config() {
        println!("    default input:  {cfg:?}");
    }
    if let Ok(configs) = device.supported_input_configs() {
        println!("    input configs:");
        for config in configs {
            println!("      {config:?}")
        }
    }

    if let Ok(cfg) = device.default_output_config() {
        println!("    default output: {cfg:?}");
    }
    if let Ok(configs) = device.supported_output_configs() {
        println!("    output configs:");
        for config in configs {
            println!("      {config:?}")
        }
    }
}
