# CPAL - Cross-Platform Audio Library

[![Actions Status](https://github.com/RustAudio/cpal/actions/workflows/platforms.yml/badge.svg)](https://github.com/RustAudio/cpal/actions/workflows/platforms.yml) [![Crates.io](https://img.shields.io/crates/v/cpal.svg)](https://crates.io/crates/cpal) [![docs.rs](https://docs.rs/cpal/badge.svg)](https://docs.rs/cpal/)

Low-level library for audio input and output, written in Rust.

For higher-level audio playback and capture, consider [Rodio](https://github.com/RustAudio/rodio) or similar libraries.

## Supported Functionality

- Enumerate audio hosts, devices, and their supported stream configurations.
- Look up devices by stable ID or by default input/output role.
- Inspect device metadata: name, manufacturer, type, and bus type.
- Build input, output, duplex, and loopback streams with compile-time or runtime sample formats.
- Play, pause, and query the buffer size and clock of a stream.

## Supported Platforms

| Platform | Default Backend | Optional Backends |
| -------- | --------------- | ----------------- |
| Android | AAudio | - |
| FreeBSD | OSS | JACK, PipeWire, PulseAudio |
| BSD | ALSA | JACK, PipeWire, PulseAudio |
| iOS | CoreAudio | - |
| Linux | ALSA | JACK, PipeWire, PulseAudio |
| macOS | CoreAudio | JACK |
| tvOS | CoreAudio | - |
| visionOS | CoreAudio | - |
| WebAssembly | Web Audio API | Audio Worklet |
| Windows | WASAPI | ASIO, JACK |

## Linux Build Dependencies

On Linux, building cpal requires the ALSA development files: `libasound2-dev` on Debian and Ubuntu, `alsa-lib-devel` on Fedora.

ALSA is needed even when using JACK, PipeWire, or PulseAudio.

The optional `realtime-dbus` feature additionally requires `libdbus-1-dev` (Debian/Ubuntu) or `dbus-devel` (Fedora). See [ALSA Real-Time Priority Promotion](#alsa-real-time-priority-promotion).

## Minimum Supported Versions

The minimum Rust version (MSRV) and minimum operating system / runtime version both depend on which audio backend and features you're using, as each platform has different dependencies:

| Backend | Platforms | MSRV | Minimum OS / runtime |
| ------- | --------- | ---- | -------------------- |
| AAudio | Android | 1.85 | Android 8.0 (API 26) |
| ALSA | Linux, BSD | 1.85 | — |
| CoreAudio | macOS | 1.85 | macOS 14.2 (loopback recording requires 14.6+) |
| CoreAudio | iOS | 1.85 | — |
| CoreAudio | tvOS | nightly | — |
| CoreAudio | visionOS | 1.85 | — |
| JACK | Linux, BSD, macOS, Windows | 1.88 | — |
| OSS | FreeBSD | 1.85 | FreeBSD 8.0 |
| PipeWire | Linux, BSD | 1.85 | PipeWire 0.3.53 |
| PulseAudio | Linux, BSD | 1.88 | — |
| WASAPI / ASIO | Windows | 1.85 | Windows 10 |
| New WASAPI (`-F wasapi-winrt`) | Windows | 1.95 | Windows 10 |
| New ASIO (`-F asio-new`) | Windows | 1.100 | Windows 10 |
| WASM (`wasm32-unknown-unknown`) | WebAssembly | 1.85 | — |
| WASM (`wasm32-unknown-emscripten`) | WebAssembly | 1.85 | Emscripten 6.0.3, wasm-bindgen 0.2.127 |
| WASM (`audioworklet`) | WebAssembly | nightly | — |

The `audioworklet` backend additionally requires `-Zbuild-std` with atomics support enabled.

## Optional Features

| Feature | Platform | Description |
| ------- | -------- | ----------- |
| `asio` | Windows | ASIO backend for low-latency audio, bypassing the Windows audio stack. Requires ASIO drivers and LLVM/Clang. See the [ASIO setup guide](#compiling-for-asio). |
| `asio-new` | Windows | Experimental pure-Rust ASIO implementation with multi-driver support and no external build requirements. |
| `audioworklet` | WebAssembly (`wasm32-unknown-unknown`) | Audio Worklet backend for lower-latency web audio than the default Web Audio API, running audio on a dedicated thread. Requires atomics support (`RUSTFLAGS="-C target-feature=+atomics,+bulk-memory,+mutable-globals"`) and `Cross-Origin` headers for `SharedArrayBuffer`. See the `audioworklet` example. |
| `custom` | All | User-defined backend implementations for audio systems not natively supported by CPAL. See `examples/custom.rs`. |
| `jack` | Linux, BSD, macOS, Windows | JACK Audio Connection Kit backend for pro-audio routing and inter-application connectivity. Requires `libjack-jackd2-dev` (Debian/Ubuntu) or `jack-devel` (Fedora). |
| `pipewire` | Linux, BSD | PipeWire media server backend. Requires `libpipewire-0.3-dev` (Debian/Ubuntu) or `pipewire-devel` (Fedora). |
| `pulseaudio` | Linux, BSD | PulseAudio sound server backend. Requires `libpulse-dev` (Debian/Ubuntu) or `pulseaudio-libs-devel` (Fedora). |
| `realtime` | Android, Linux, Windows | Raises the audio callback thread to real-time or high-priority scheduling for lower latency. On Linux, requires `CAP_SYS_NICE`, root, or an `rtprio` limit granted via `limits.conf` or systemd, unless `realtime-dbus` is also enabled. |
| `realtime-dbus` | Linux | Uses `rtkit` via D-Bus for RT scheduling on Linux desktop systems. Implies `realtime` on all platforms. Requires `libdbus-1-dev` on Linux. |
| `wasapi-winrt` | Windows | Rewrite of the WASAPI host, intended to replace the current one soon. |
| `wasm-bindgen` | WebAssembly (`wasm32-unknown-emscripten`, `wasm32-unknown-unknown`) | Web Audio API backend for browser-based audio; required for any WebAssembly audio support. See the `webaudio` example. |

See the [beep example](examples/beep.rs) for selecting the backend at runtime.

## Compiling for Android

Package and build with [`cargo-apk`](https://github.com/rust-mobile/cargo-apk); see `examples/android` for a working `Cargo.toml` and entry point.

CPAL embedded via JNI, `flutter_rust_bridge`, or another harness outside `cargo-apk` needs the AAudio backend's `JavaVM`/`Activity` context set manually. Set it before any CPAL call, from`JNI_OnLoad` or equivalent, to prevent a panic:

```rust
ndk_context::initialize_android_context(vm_ptr, activity_ptr);
```

## Compiling for ASIO

### Locating the ASIO SDK

The location of ASIO SDK is exposed to CPAL by setting the `CPAL_ASIO_DIR` environment variable.

The build script will try to find the ASIO SDK by following these steps in order:

1. Check if `CPAL_ASIO_DIR` is set and if so use the path to point to the SDK.
2. Check if the ASIO SDK is already installed in the temporary directory, if so use that and set the path of `CPAL_ASIO_DIR` to the output of `std::env::temp_dir().join("asio_sdk")`.
3. If the ASIO SDK is not already installed, download it from <https://www.steinberg.net/asiosdk> and install it in the temporary directory. The path of `CPAL_ASIO_DIR` will be set to the output of `std::env::temp_dir().join("asio_sdk")`.

In an ideal situation you don't need to worry about this step.

### Preparing the Build Environment

1. **Install LLVM/Clang**: `bindgen`, the library used to generate bindings to the C++ SDK, requires clang. Download and install LLVM from <http://releases.llvm.org/download.html> under the "Pre-Built Binaries" section.

2. **Set LIBCLANG_PATH**: Add the LLVM `bin` directory to a `LIBCLANG_PATH` environment variable. If you installed LLVM to the default directory, this should work in the command prompt:

   ```bat
   setx LIBCLANG_PATH "C:\Program Files\LLVM\bin"
   ```

3. **Install ASIO Drivers** (optional for testing): If you don't have any ASIO devices or drivers available, you can download and install ASIO4ALL from <http://www.asio4all.org/>. Be sure to enable the "offline" feature during installation.

4. **Visual Studio**: The build script assumes Microsoft Visual Studio is installed. It will try to find `vcvarsall.bat` and execute it with the right host and target architecture. If needed, you can manually execute it:

   ```bat
   "C:\Program Files (x86)\Microsoft Visual Studio\2019\Community\VC\Auxiliary\Build\vcvarsall.bat" amd64
   ```

   For more information see the [vcvarsall.bat documentation](https://docs.microsoft.com/en-us/cpp/build/building-on-the-command-line).

### Using ASIO in Your Application

1. **Enable the feature** in your `Cargo.toml`:

   ```toml
   cpal = { version = "*", features = ["asio"] }
   ```

2. **Select the ASIO backend** in your code:

   ```rust
   let host = cpal::host_from_id(cpal::HostId::Asio)
       .expect("failed to initialise ASIO host");
   ```

### Cross-Compilation

When Windows is the host and target OS, the build script supports all cross-compilation targets supported by the MSVC compiler.

It is also possible to compile Windows applications with ASIO support on Linux and macOS using the MinGW-w64 toolchain.

**Requirements:**

- Include the MinGW-w64 include directory in your `CPLUS_INCLUDE_PATH` environment variable
- Include the LLVM include directory in your `CPLUS_INCLUDE_PATH` environment variable

**Example for macOS** (targeting `x86_64-pc-windows-gnu` with `mingw-w64` installed via brew):

```sh
export CPLUS_INCLUDE_PATH="$CPLUS_INCLUDE_PATH:/opt/homebrew/Cellar/mingw-w64/11.0.1/toolchain-x86_64/x86_64-w64-mingw32/include"
```

## Compiling for WebAssembly

If you are interested in using CPAL with WebAssembly, please see [this guide](https://github.com/RustAudio/cpal/wiki/Setting-up-a-new-CPAL-WASM-project) in our Wiki which walks through setting up a new project from scratch. Some of the examples in this repository also provide working configurations that you can use as reference.

## Troubleshooting

### No Default Device Available

If you receive errors about no default input or output device:

- **Linux/PipeWire:** Check that PipeWire is running: `pw-cli info`
- **Linux/PulseAudio:** Check that PulseAudio is running: `pulseaudio --check`
- **macOS:** Check System Preferences > Sound for available devices
- **Mobile (iOS/Android):** Ensure your app has microphone/audio permissions
- **Windows:** Verify your audio device is enabled in Sound Settings

## ALSA, PipeWire, and PulseAudio

When PipeWire or PulseAudio is running, it holds the ALSA `default` device exclusively. A second stream attempting to open it via the ALSA host will fail with a `DeviceBusy` error. To route audio through the sound server via ALSA, use the bridge devices `pipewire` or `pulse` instead of `default`. Better yet, use the `pipewire` or `pulseaudio` cpal features for native integration.

On targets without a sound server, address devices directly as `hw:` or `plughw:`.

### Buffer Size Issues

`BufferSize::Default` uses the system-configured device default, which on **ALSA** can range from a PipeWire quantum (typically 1024 frames) to `u32::MAX` on misconfigured or exotic hardware. A very deep buffer causes samples to be consumed far faster than audible playback, making audio appear to fast-forward ahead of actual output.

Configure the system and/or request a fixed size in your application:

| System | File | Setting |
| ------ | ---- | ------- |
| ALSA | `~/.asoundrc` or `/etc/asound.conf` | `buffer_size`, `periods` * `period_size` |
| PipeWire | `~/.config/pipewire/pipewire.conf.d/` | `default.clock.quantum` |
| PulseAudio | `~/.config/pulse/daemon.conf` | `default-fragments` * `default-fragment-size-msec` |

```rust
config.buffer_size = cpal::BufferSize::Fixed(1024);
```

Query `device.default_output_config()?.buffer_size()` for valid ranges. Smaller buffers reduce latency but increase CPU load and the risk of glitches.

### PipeWire Audio Glitches

If a stream's sample rate does not match PipeWire's clock rate, PipeWire resamples it. On the ALSA, JACK, and PulseAudio compatibility layers it provides, that can cause audible glitches or underruns, especially at small buffer sizes, without an xrun being reported.

The native `pipewire` cpal feature is less susceptible to it, but if you must use a PipeWire bridge, then match the stream's sample rate to PipeWire's clock rate, or remove the mismatched rate from `default.clock.allowed-rates`. Larger, power-of-two buffer sizes tend to help as well.

### ALSA Real-Time Priority Promotion

RT promotion is only attempted for a whitelist of PCM types: direct hardware PCMs (`hw:`) and pure format-conversion plugins (linear, A-law, mu-law, ADPCM, float, IEC 958).

`RealtimeDenied` is emitted on the error callback only when promotion is attempted but fails, which happens when the process lacks the resource limits to acquire `SCHED_FIFO`. While RT priority is desirable for low latency, the stream will continue to play at the default scheduling priority.

On Linux, `realtime` alone promotes via `SCHED_FIFO` directly, requiring `CAP_SYS_NICE`, root, or an `rtprio` limit granted in `limits.conf` (e.g. `@audio - rtprio 95`) or systemd's `LimitRTPRIO`. Use `realtime-dbus` instead to have `rtkit` arrange this over D-Bus, without manual configuration.

Independently of RT scheduling, some systems need the user added to the `audio` group for ALSA device access via `udev` (`usermod -aG audio "$USER"`, then re-login).

### Build Errors

If you are unable to build the library:

- Verify you have installed the required development libraries, as documented above
- **ASIO on Windows:** Verify `CPAL_ASIO_DIR` and `LIBCLANG_PATH` are set and LLVM is installed

## Duplex Devices

cpal doesn't compose devices itself; it needs a device that already claims both capture and playback.

On ALSA, that needs no extra setup if capture and playback are on the same `hw:`/`plughw:` device (most built-in and USB audio). If they are on separate cards, combine them into one named PCM with ALSA's `asym` plugin in `~/.asoundrc` or `/etc/asound.conf`, then address that name as the device.

On JACK, any client can register both input and output ports, so `default_duplex_device` needs no additional server-side setup beyond a running `jackd`.

## Examples

CPAL comes with several examples in `examples/`.

Run an example with:

```sh
cargo run --example beep
```

For platform-specific features, enable the relevant features:

```sh
cargo run --example beep --features asio        # Windows ASIO backend
cargo run --example beep --features jack        # JACK backend
cargo run --example beep --features pipewire    # PipeWire backend
cargo run --example beep --features pulseaudio  # PulseAudio backend
```

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## Resources

- **Documentation:** [docs.rs/cpal](https://docs.rs/cpal)
- **Examples:** [examples/](examples/) directory in this repository
- **Higher-level playback and capture:** [Rodio](https://github.com/RustAudio/rodio) or similar libraries
- **Discord:** Join the [#cpal channel](https://discord.gg/vPmmSgJSPV) for questions and discussion
- **GitHub:** [Report issues](https://github.com/RustAudio/cpal/issues) and [view source code](https://github.com/RustAudio/cpal)
- **RustAudio:** Part of the [RustAudio organization](https://github.com/RustAudio)

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) for details.
