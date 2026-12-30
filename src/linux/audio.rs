//! Audio capture through GStreamer's PulseAudio source, which PipeWire also serves: desktop
//! audio is the monitor of an output, the microphone an input; 48 kHz stereo f32.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::audio::{CHANNELS, Device, InputKind, InputShared, SAMPLE_RATE};
use crate::i18n::tr;

/// Desktop audio comes from the monitor of an output; anything else is an input.
fn is_monitor(device: &gst::Device) -> bool {
    device.properties().and_then(|p| p.get::<String>("device.class").ok()).as_deref() == Some("monitor")
}

/// The name `pulsesrc` knows the device by.
fn source_name(device: &gst::Device) -> Option<String> {
    let element = device.create_element(None).ok()?;
    element.find_property("device")?;
    element.property::<Option<String>>("device")
}

/// Watches the audio sources. With GStreamer's PipeWire plugin installed, its provider hides the
/// PulseAudio one, whose devices are the ones pulsesrc records; its own ones are left out later,
/// having no `device` to give pulsesrc (`source_name`).
fn audio_monitor() -> gst::DeviceMonitor {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some("Audio/Source"), None);
    monitor.set_show_all_devices(true);
    monitor
}

/// Devices for an input kind.
pub fn list_devices(kind: InputKind) -> Vec<Device> {
    if gst::init().is_err() || matches!(kind, InputKind::Application(_)) {
        return Vec::new();
    }
    #[cfg(test)]
    let _provider = super::DEVICE_PROVIDER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let monitor = audio_monitor();
    if monitor.start().is_err() {
        return Vec::new();
    }
    let devices = monitor.devices();
    monitor.stop();
    devices
        .into_iter()
        .filter(|d| is_monitor(d) == (kind == InputKind::System))
        .filter_map(|d| Some(Device { id: source_name(&d)?, name: d.display_name().to_string() }))
        .collect()
}

/// Captures from `device_id`, or the default output's monitor / default input when `None`. With no
/// microphone left, the sound server hands over desktop audio in its place: that is not recorded as
/// the microphone, and is an error until the server goes back to one by itself.
pub fn capture(kind: InputKind, device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    gst::init()?;
    let device = match (kind, device_id) {
        (InputKind::Application(_) | InputKind::SystemExcept(_), _) => return Err(super::not_yet().into()),
        (_, Some(id)) => Some(id.to_owned()),
        (InputKind::System, None) => Some("@DEFAULT_MONITOR@".to_owned()),
        (InputKind::Microphone, None) => None,
    };
    let pipeline = gst::parse::launch(&format!(
        "pulsesrc name=src client-name=tinycorder ! audioconvert ! audioresample \
         ! audio/x-raw,format=F32LE,layout=interleaved,rate={SAMPLE_RATE},channels={CHANNELS} \
         ! appsink name=sink sync=false"
    ))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| "not a pipeline")?;
    let src = pipeline.by_name("src").ok_or("no source")?;
    if let Some(device) = device {
        src.set_property("device", device);
    }
    // Whether a microphone's sound comes from the monitor of an output now. Kept as it changes: asking
    // the source at each block disturbs the sound.
    let from_output = Arc::new(AtomicBool::new(false));
    if kind == InputKind::Microphone {
        let from_output = from_output.clone();
        src.connect_notify(Some("current-device"), move |src, _| {
            let device = src.property::<Option<String>>("current-device");
            from_output.store(device.is_some_and(|d| d.ends_with(".monitor")), Ordering::Relaxed);
        });
    }
    let sink = pipeline.by_name("sink").and_then(|e| e.downcast::<gst_app::AppSink>().ok()).ok_or("no sink")?;
    super::encoder::play(&pipeline)?;
    let bus = pipeline.bus().ok_or("no bus")?;
    let mut result = Ok(());
    let mut working = None;
    while !shared.stopped() {
        if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = message.view() {
                result = Err(e.error().to_string().into());
            }
            break;
        }
        match sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
            Some(sample) => {
                if working.is_none() {
                    // The first one is not always told.
                    src.notify("current-device");
                }
                let works = !from_output.load(Ordering::Relaxed);
                if working.replace(works) != Some(works) {
                    if works {
                        shared.opened();
                    } else {
                        shared.failed(tr!("el dispositivo se desconectó o se desactivó", "the device was unplugged or turned off").to_owned());
                    }
                }
                if !works {
                    shared.silent();
                    continue;
                }
                let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) else { continue };
                shared.deliver(map.as_slice().as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect());
            }
            None if sink.is_eos() => {
                result = Err(tr!("la entrada de audio dejó de enviar sonido", "the audio input stopped sending sound").into());
                break;
            }
            None => shared.silent(),
        }
    }
    let _ = pipeline.set_state(gst::State::Null);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_list_shows_the_devices_pulsesrc_records() {
        gst::init().unwrap();
        // With GStreamer's PipeWire plugin installed, its provider hides the PulseAudio one,
        // whose devices are the ones pulsesrc records: Settings listed only "Default".
        assert!(audio_monitor().shows_all_devices());
    }

    #[test]
    #[ignore = "needs a sound server, with pactl; it makes a microphone and changes the default devices"]
    fn without_a_microphone_desktop_audio_does_not_take_its_place() {
        use crate::audio::Input;
        use std::time::Duration;
        gst::init().unwrap();
        // PipeWire takes a moment to find what was just made.
        let pactl = |arguments: &[&str]| {
            let found = (0..50).find_map(|_| {
                let answer = std::process::Command::new("pactl").args(arguments).output().unwrap();
                if !answer.status.success() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                answer.status.success().then_some(answer.stdout)
            });
            String::from_utf8(found.unwrap_or_else(|| panic!("{arguments:?}"))).unwrap().trim().to_owned()
        };
        let output = |name: &str| pactl(&["load-module", "module-null-sink", &format!("sink_name={name}")]);
        let plug_in = || {
            let module = pactl(&["load-module", "module-remap-source", "source_name=microphone", "master=spoken.monitor"]);
            pactl(&["set-default-source", "microphone"]);
            module
        };
        let play = |volume: f32, to: &str| {
            let sound = format!("audiotestsrc is-live=true volume={volume} ! audio/x-raw,rate=48000,channels=2 ! pulsesink device={to}");
            let pipeline = gst::parse::launch(&sound).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();
            pipeline
        };
        let (speakers, spoken) = (output("speakers"), output("spoken"));
        pactl(&["set-default-sink", "speakers"]);
        let microphone = plug_in();
        let sounds = [play(0.2, "speakers"), play(0.9, "spoken")];
        // On Default, and chosen in Settings.
        let inputs = [None, Some("microphone".to_owned())].map(|device| Input::start(InputKind::Microphone, device, 1.0, None));
        let heard = || {
            std::thread::sleep(Duration::from_millis(3500));
            inputs.each_ref().map(|input| {
                let sound = match input.shared.stereo_peaks().0 {
                    peak if peak > 0.5 => "a voice",
                    peak if peak > 0.05 => "the desktop",
                    _ => "nothing",
                };
                (sound, input.shared.error().is_some())
            })
        };
        let plugged_in = heard();
        pactl(&["unload-module", &microphone]);
        let unplugged = heard();
        let microphone = plug_in();
        let back = heard();
        drop(inputs);
        for sound in sounds {
            sound.set_state(gst::State::Null).unwrap();
        }
        for module in [&microphone, &speakers, &spoken] {
            pactl(&["unload-module", module]);
        }
        assert_eq!([plugged_in, unplugged, back], [[("a voice", false); 2], [("nothing", true); 2], [("a voice", false); 2]]);
    }
}
