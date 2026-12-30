//! Audio capture through GStreamer's PulseAudio source, which PipeWire also serves: desktop
//! audio is the monitor of an output, the microphone an input; 48 kHz stereo f32.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

use crate::audio::{CHANNELS, Device, InputKind, InputShared, SAMPLE_RATE};
use crate::i18n::tr;

/// How often the default output is looked for, as long as desktop audio is captured, also with nothing
/// recorded. Each time starts a `DeviceMonitor`: some 35 ms of CPU on a slow PC.
const LOOK: Duration = Duration::from_secs(3);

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

/// Watches the audio devices of a class ("Audio/Source" or "Audio/Sink"). With GStreamer's PipeWire
/// plugin installed, its provider hides the PulseAudio one, whose devices are the ones pulsesrc
/// records; its own ones are left out later, having no `device` to give pulsesrc (`source_name`).
fn audio_monitor(class: &str) -> gst::DeviceMonitor {
    let monitor = gst::DeviceMonitor::new();
    monitor.add_filter(Some(class), None);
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
    let monitor = audio_monitor("Audio/Source");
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

/// Whether the sound server is PipeWire: its outputs have a `node.name`. Only those of GStreamer's
/// PulseAudio provider count, as PipeWire can also run next to PulseAudio, for the screen.
fn on_pipewire() -> bool {
    #[cfg(test)]
    let _provider = super::DEVICE_PROVIDER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let monitor = audio_monitor("Audio/Sink");
    if monitor.start().is_err() {
        return false;
    }
    let of_pulse = |output: &gst::Device| output.type_().name() == "GstPulseDevice";
    let found = monitor.devices().iter().any(|output| of_pulse(output) && output.properties().is_some_and(|p| p.has_field("node.name")));
    monitor.stop();
    found
}

/// Tells the monitor of the default output, again and again until `capture` ends. From GStreamer
/// 1.28 on, a `DeviceMonitor` tells the default there was when the one before it ran, so each is left
/// running until the next.
fn tell_default(told: &mpsc::Sender<String>, ended: &mpsc::Receiver<()>) {
    let is_default = |output: &gst::Device| output.properties().and_then(|p| p.get::<bool>("is-default").ok()) == Some(true);
    let mut capturing = true;
    while capturing {
        #[cfg(test)]
        let _provider = super::DEVICE_PROVIDER_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let monitor = audio_monitor("Audio/Sink");
        let started = monitor.start().is_ok();
        if let Some(output) = monitor.devices().iter().filter(|d| is_default(d)).find_map(source_name) {
            let _ = told.send(format!("{output}.monitor"));
        }
        capturing = ended.recv_timeout(LOOK) == Err(mpsc::RecvTimeoutError::Timeout);
        if started {
            monitor.stop();
        }
    }
}

/// Captures from `device_id`, or the default output's monitor / default input when `None`. PipeWire
/// goes on with another default by itself, and so does PulseAudio with an input. Desktop audio it
/// leaves on the old output, or moves to the microphone: there, its monitor is opened again.
/// With no microphone left, the sound server hands over desktop audio in its place: that is not
/// recorded as the microphone, and is an error until the server goes back to one by itself.
pub fn capture(kind: InputKind, device_id: Option<&str>, shared: &InputShared) -> Result<(), Box<dyn Error>> {
    gst::init()?;
    let (told, defaults) = mpsc::channel();
    // Dropped as this ends, which ends the thread.
    let (_ends, ended) = mpsc::channel();
    let watched = kind == InputKind::System && !on_pipewire();
    if watched && device_id.is_none() {
        // On a thread of its own: sound would wait for the answer.
        thread::spawn(move || tell_default(&told, &ended));
    }
    let mut tried = None;
    while !shared.stopped() {
        stream(kind, device_id, shared, watched.then_some(&defaults), &mut tried)?;
    }
    Ok(())
}

/// Whether desktop audio has to be opened again: it comes from another monitor than the default one.
/// Only once for the same two, kept in `tried`, as one that cannot be opened is not tried over and over.
fn elsewhere(default: String, from: &str, tried: &mut Option<(String, String)>) -> bool {
    let now = (default != from).then(|| (default, from.to_owned()));
    let again = now.is_some() && *tried != now;
    *tried = now;
    again
}

/// Captures until asked to stop, or until desktop audio has to be opened again for another output.
/// `defaults`, with PulseAudio only, tells the monitor of the default one; for `tried`, see `elsewhere`.
fn stream(
    kind: InputKind, device_id: Option<&str>, shared: &InputShared, defaults: Option<&mpsc::Receiver<String>>, tried: &mut Option<(String, String)>,
) -> Result<(), Box<dyn Error>> {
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
    // Where watched desktop audio comes from now. Kept as it changes: asked for at each block, it disturbed the sound.
    let from: Arc<Mutex<String>> = Arc::default();
    // When the output goes away, PulseAudio goes on with the default input: the microphone, or the
    // monitor of another output.
    let wanted = |from: &str| device_id.map_or(from.ends_with(".monitor"), |chosen| from == chosen);
    let current = |src: &gst::Element| src.property::<Option<String>>("current-device").unwrap_or_default();
    if defaults.is_some() {
        let from = from.clone();
        src.connect_notify(Some("current-device"), move |src, _| {
            let now = current(src);
            *from.lock().unwrap() = now;
        });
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
    let (mut working, mut on_output) = (None, false);
    let mut held = Vec::new();
    while !shared.stopped() {
        if let Some(message) = bus.pop_filtered(&[gst::MessageType::Error]) {
            if let gst::MessageView::Error(e) = message.view() {
                result = Err(e.error().to_string().into());
            }
            break;
        }
        match sink.try_pull_sample(gst::ClockTime::from_mseconds(50)) {
            Some(sample) => {
                if working.is_none() && defaults.is_some() {
                    let now = current(&src);
                    let mut from = from.lock().unwrap();
                    if from.is_empty() {
                        *from = now;
                    }
                }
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
                if let Some(defaults) = defaults {
                    let from = from.lock().unwrap();
                    if !wanted(&from) {
                        // Not opened again and again where there is no output.
                        if device_id.is_some() || !on_output {
                            result = Err(tr!("la entrada de audio dejó de enviar sonido", "the audio input stopped sending sound").into());
                        }
                        break;
                    }
                    // Opened where it was to be: from now on it can be opened there again.
                    if !std::mem::replace(&mut on_output, true) && tried.as_ref().is_some_and(|(default, _)| *default == *from) {
                        *tried = None;
                    }
                    if defaults.try_iter().last().is_some_and(|default| elsewhere(default, &from, tried)) {
                        break;
                    }
                }
                let Some(map) = sample.buffer().and_then(|b| b.map_readable().ok()) else { continue };
                let mut samples = map.as_slice().as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                // Desktop audio one block late (about 10 ms): that it comes from elsewhere is told after the first one.
                if defaults.is_some() {
                    std::mem::swap(&mut held, &mut samples);
                }
                shared.deliver(samples);
            }
            None if sink.is_eos() => {
                result = Err(tr!("la entrada de audio dejó de enviar sonido", "the audio input stopped sending sound").into());
                break;
            }
            None => {
                // No more came: with the next sound it would be heard late. Asked for anew, as `from`
                // may be about to change.
                let last = std::mem::take(&mut held);
                if !last.is_empty() && wanted(&current(&src)) {
                    shared.deliver(last);
                }
                shared.silent();
            }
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
        assert!(audio_monitor("Audio/Source").shows_all_devices());
    }

    #[test]
    fn desktop_audio_goes_back_to_an_output_each_time_it_is_plugged_in() {
        let mut tried = None;
        let mut elsewhere = |default: &str, from: &str| elsewhere(default.to_owned(), from, &mut tried);
        assert!(!elsewhere("headset", "headset"));
        // Unplugged, opened again on the speakers, and plugged in before the default was looked for.
        assert!(elsewhere("headset", "speakers"));
        assert!(!elsewhere("headset", "headset"));
        assert!(elsewhere("headset", "speakers"), "the second time too");
        // It cannot be opened: not over and over, until another becomes the default.
        assert!(!elsewhere("headset", "speakers"));
        assert!(elsewhere("dock", "speakers"));
    }

    #[test]
    #[ignore = "needs a sound server, with pactl; it makes outputs that go nowhere and changes the default ones"]
    fn desktop_audio_follows_the_default_output_and_is_never_the_microphone() {
        use std::time::Instant;
        gst::init().unwrap();
        let pactl = |arguments: &[&str]| {
            let answer = std::process::Command::new("pactl").args(arguments).output().unwrap();
            assert!(answer.status.success(), "{arguments:?}");
            String::from_utf8(answer.stdout).unwrap().trim().to_owned()
        };
        let output = |name: &str| pactl(&["load-module", "module-null-sink", &format!("sink_name={name}")]);
        let play = |volume: f32, to: &str| {
            let sound = format!("audiotestsrc is-live=true wave=square volume={volume} ! audio/x-raw,rate=48000,channels=2 ! pulsesink {to}");
            let pipeline = gst::parse::launch(&sound).unwrap();
            pipeline.set_state(gst::State::Playing).unwrap();
            pipeline.state(gst::ClockTime::from_seconds(5)).0.unwrap();
            pipeline
        };
        let (first, second, spoken) = (output("first"), output("second"), output("spoken"));
        // A chosen output that goes away, with no microphone: PulseAudio moves its listeners to another output.
        let chosen_one = output("chosen");
        pactl(&["set-default-source", "first.monitor"]);
        let shared = Arc::new(InputShared::for_test());
        let capturing = thread::spawn({
            let shared = shared.clone();
            move || capture(InputKind::System, Some("chosen.monitor"), &shared).is_err()
        });
        thread::sleep(Duration::from_secs(1));
        let before = capturing.is_finished();
        pactl(&["unload-module", &chosen_one]);
        // An output with nothing playing sends its silence every 2 s or so.
        let unplugged = Instant::now();
        while !capturing.is_finished() && unplugged.elapsed() < Duration::from_secs(6) {
            thread::sleep(Duration::from_millis(50));
        }
        shared.end_for_test();
        let chosen = (before, capturing.join().unwrap());
        let microphone = pactl(&["load-module", "module-remap-source", "source_name=microphone", "master=spoken.monitor"]);
        pactl(&["set-default-source", "microphone"]);
        pactl(&["set-default-sink", "first"]);
        // An application, on the default output whichever that is, and a voice, louder.
        let sounds = [play(0.2, ""), play(0.9, "device=spoken")];
        let shared = Arc::new(InputShared::for_test());
        let capturing = thread::spawn({
            let shared = shared.clone();
            move || capture(InputKind::System, None, &shared).map_err(|e| e.to_string())
        });
        // The loudest that is heard once a change has been noticed, and before.
        let heard = || {
            let (start, mut before, mut after) = (Instant::now(), 0f32, 0f32);
            while start.elapsed() < Duration::from_secs(7) {
                thread::sleep(Duration::from_millis(10));
                let loudest = if start.elapsed() < Duration::from_secs(6) { &mut before } else { &mut after };
                *loudest = loudest.max(shared.stereo_peaks().0);
            }
            [before, after].map(|peak| (peak * 10.0).round() / 10.0)
        };
        let on_first = heard();
        pactl(&["set-default-sink", "second"]);
        let on_second = heard();
        pactl(&["set-default-sink", "first"]);
        let on_first_again = heard();
        // Unplugged: PulseAudio moves its listeners to the default input.
        pactl(&["unload-module", &first]);
        let unplugged = heard();
        shared.end_for_test();
        let ended = capturing.join().unwrap();
        for sound in sounds {
            sound.set_state(gst::State::Null).unwrap();
        }
        for module in [&microphone, &second, &spoken] {
            pactl(&["unload-module", module]);
        }
        let heard = [on_first, on_second, on_first_again, unplugged];
        // The chosen output is an error once it goes away, and not before. PipeWire goes on with the
        // default one, never with the microphone.
        assert_eq!((heard, ended, chosen), ([[0.2; 2]; 4], Ok(()), (false, !on_pipewire())));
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
