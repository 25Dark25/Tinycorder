//! What every platform's encoder shares: the recording clock, encoded packets, and where they
//! go (the recording file and the replay buffer). The platform supplies the `Muxer` that
//! writes MP4 files.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::i18n::tr;

/// Packet times are in 100 ns units, like Media Foundation's.
pub const TICKS_PER_SECOND: i64 = 10_000_000;

/// How long an AAC packet lasts, 1024 samples.
const AAC_PACKET: i64 = 1024 * TICKS_PER_SECOND / crate::audio::SAMPLE_RATE as i64;

/// One encoded video frame or block of audio.
#[derive(Clone, Debug)]
pub struct Packet {
    /// Shared, so the replay buffer is copied without copying what was encoded.
    pub data: Arc<[u8]>,
    /// 100 ns units since the recording clock started.
    pub time: i64,
    pub duration: i64,
    /// A video keyframe (playback can start here); always true for audio.
    pub key: bool,
    /// The audio track it belongs to, in the file's order (`Audio::tracks`). Always 0 for video.
    pub track: u8,
}

/// A file's audio: how its tracks are encoded, all alike, and how many there are. With the
/// sources recorded apart, each source comes first and the mix last: players that do not choose
/// by the tracks' flags (Windows' Media Foundation) play the last one; the others play the one
/// marked as the default, also the mix (see `mp4::defragment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audio<F> {
    pub format: F,
    pub tracks: usize,
}

/// Writes already encoded packets into an MP4 file.
pub trait Muxer: Sized + Send {
    /// How an encoded stream is described to the muxer (codec, size, codec data...).
    type Format: Clone + Send;

    /// Creates the file; packet times are shifted so it starts at `start` (a video keyframe).
    fn create(path: &Path, video: &Self::Format, audio: Option<&Audio<Self::Format>>, start: i64) -> Result<Self, String>;
    /// Writes a packet; audio from before the file's start is skipped.
    fn write(&self, video: bool, packet: &Packet) -> Result<(), String>;
    fn finish(self) -> Result<(), String>;
}

/// The encoding clock: video and audio times are taken from it. It never pauses: pausing the
/// recording takes the time out of the file only (`Outputs::set_file_paused`), so the replay
/// buffer goes on.
pub struct Clock(Mutex<ClockState>);

struct ClockState {
    start: Instant,
    /// The time last read, and the time the computer slept since the start.
    last: Duration,
    asleep: Duration,
    /// How far tests moved the clock on: an `Instant` can't go back before the computer started.
    #[cfg(test)]
    ahead: Duration,
}

impl ClockState {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            last: Duration::ZERO,
            asleep: Duration::ZERO,
            #[cfg(test)]
            ahead: Duration::ZERO,
        }
    }

    fn now(&self) -> Duration {
        let now = self.start.elapsed();
        #[cfg(test)]
        let now = now + self.ahead;
        now.saturating_sub(self.asleep)
    }
}

/// A jump of the clock at least this long is the computer having slept, and is left out: the
/// encoder and the mixer read the clock every few milliseconds while it is awake. Windows' clock
/// counts the time asleep, and making up for it filled the recording with hours of silence and
/// allocated them at once; Linux's clock already stops.
const SLEEP_GAP: Duration = Duration::from_secs(5);

impl Clock {
    pub fn new() -> Self {
        Self(Mutex::new(ClockState::new()))
    }

    pub fn restart(&self) {
        *self.0.lock().unwrap() = ClockState::new();
    }

    /// Time since the last restart, sleeps of the computer left out.
    pub fn elapsed(&self) -> Duration {
        let mut clock = self.0.lock().unwrap();
        let now = clock.now();
        if now >= clock.last + SLEEP_GAP {
            let asleep = now - clock.last;
            clock.asleep += asleep;
        } else {
            clock.last = clock.last.max(now);
        }
        clock.last
    }

    /// Moves the clock on by `by`, as time passing (or the computer sleeping) would.
    #[cfg(test)]
    pub fn move_on(&self, by: Duration) {
        self.0.lock().unwrap().ahead += by;
    }
}

/// Where encoded packets go: the recording file and the replay buffer, each optional. Shared
/// with the app, which turns them on and off while the encoder runs.
pub struct Outputs<M: Muxer> {
    /// The recording asked for, and its file once a keyframe has arrived.
    path: Option<PathBuf>,
    file: Option<Paced<M>>,
    /// Audio not yet in the file: from the last second, or since the recording was asked for.
    pending_audio: VecDeque<Packet>,
    replay: Option<Ring>,
    /// Files stopped while the encoder goes on, which still get what it has from before.
    stopped: Vec<Rest>,
    video_format: Option<M::Format>,
    audio_format: Option<Audio<M::Format>>,
    /// The encoder should make its next frame a keyframe, for a recording to start on.
    keyframe_wanted: bool,
    /// Why the recording failed, and why the encoder did (which outlives the recording).
    error: Option<String>,
    encoder_error: Option<String>,
    /// While paused nothing reaches the file, which goes on at the first keyframe after (`resuming`),
    /// its times moved back by the pause; the replay buffer keeps everything.
    paused: bool,
    resuming: bool,
    /// When it was last resumed: the encoder may still have frames from the pause to hand over.
    resumed: i64,
    /// Time taken out of the file by pauses, where the last pause began and ended (its video), the
    /// file's first time and the end of its last video packet (encoder times).
    skipped: i64,
    paused_from: i64,
    resumed_at: i64,
    file_start: i64,
    file_end: i64,
    /// File time of the last audio written on each track, and what it was when the file last
    /// went on: a pause can fall when one track has more written than the others.
    audio_end: Vec<i64>,
    audio_from: Vec<i64>,
    /// How far the times of each track are ahead of its packets played back to back.
    audio_drift: Vec<i64>,
    /// What has been written to the file so far: the encoded data, without the MP4 boxes.
    file_bytes: u64,
}

impl<M: Muxer> Default for Outputs<M> {
    fn default() -> Self {
        Self {
            path: None,
            file: None,
            pending_audio: VecDeque::new(),
            replay: None,
            stopped: Vec::new(),
            video_format: None,
            audio_format: None,
            keyframe_wanted: false,
            error: None,
            encoder_error: None,
            paused: false,
            resuming: false,
            resumed: 0,
            skipped: 0,
            paused_from: 0,
            resumed_at: 0,
            file_start: 0,
            file_end: 0,
            audio_end: Vec::new(),
            audio_from: Vec::new(),
            audio_drift: Vec::new(),
            file_bytes: 0,
        }
    }
}

impl<M: Muxer> Outputs<M> {
    /// Starts recording to `path` at the next keyframe, which is asked for right away.
    pub fn start_file(&mut self, path: PathBuf) {
        (self.path, self.file, self.keyframe_wanted) = (Some(path), None, true);
        // A failed encoder makes no frame for it.
        self.error = self.encoder_error.clone();
        (self.paused, self.resuming, self.skipped, self.paused_from, self.resumed_at) = (false, false, 0, 0, 0);
        self.audio_end.clear();
        self.audio_from.clear();
        self.audio_drift.clear();
        self.file_bytes = 0;
    }

    /// Pauses or resumes the recording (not the replay buffer), `now` on the recording clock, which
    /// starts again with the encoder: zero before that.
    pub fn set_file_paused(&mut self, paused: bool, now: Duration) {
        if self.path.is_none() || paused == self.paused {
            return;
        }
        self.paused = paused;
        if paused {
            // Paused again before the file went on: that resume is called off, or the keyframe
            // it waited for would take the first pause out a second time.
            self.paused_from = self.file_end;
            self.resuming = false;
            self.pending_audio.clear();
        } else {
            // The file goes on at a keyframe, asked for now; audio from then on waits for it.
            (self.resuming, self.keyframe_wanted, self.resumed) = (true, true, (now.as_nanos() / 100) as i64);
            self.pending_audio.clear();
        }
    }

    /// Withdraws a recording before its file exists. A first keyframe arriving while capture
    /// stops must not create a file after its repair entry has been removed.
    /// A failed recording keeps its path and repair entry so the failure is reported at Stop.
    pub fn cancel_unstarted_file(&mut self) -> Option<PathBuf> {
        if self.file.is_some() || self.error.is_some() { return None }
        self.path.take()
    }

    pub fn file_paused(&self) -> bool {
        self.paused
    }

    /// How long the file is so far, pauses left out.
    pub fn recorded(&self) -> Duration {
        let ticks = if self.file.is_some() { self.file_end - self.file_start - self.skipped } else { 0 };
        Duration::from_nanos(ticks.max(0) as u64 * 100)
    }

    /// About how big the file is so far, in bytes.
    pub fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// The recording asked for has failed (its file could not be created or written, or the
    /// encoder failed): it should be stopped, and finishing it reports why.
    pub fn failed(&self) -> bool {
        self.path.is_some() && self.error.is_some()
    }

    /// Stops recording while the encoder goes on for the replay buffer, `now` on the recording clock.
    /// What was recorded until then may still be on its way: finishing the file, on another thread,
    /// waits for it. Another recording can start meanwhile.
    pub fn stop_file(&mut self, now: Duration) -> StoppedFile<M> {
        let goes_on = Self {
            replay: self.replay.take(),
            stopped: std::mem::take(&mut self.stopped),
            video_format: self.video_format.clone(),
            audio_format: self.audio_format.clone(),
            // Both may still start at the keyframe this sound waits for.
            pending_audio: self.pending_audio.clone(),
            keyframe_wanted: self.keyframe_wanted,
            encoder_error: self.encoder_error.clone(),
            ..Self::default()
        };
        let file = std::mem::replace(self, goes_on);
        let (until, (tx, packets)) = ((now.as_nanos() / 100) as i64, mpsc::channel());
        // Nothing to wait for after an error, or before the encoder's first frame.
        if file.error.is_none() && file.video_format.is_some() {
            let tracks = file.audio_format.as_ref().map_or(0, |a| a.tracks as u8);
            let streams = std::iter::once((true, 0)).chain((0..tracks).map(|track| (false, track))).collect();
            self.stopped.push(Rest { until, streams, packets: tx, expires: Instant::now() + LAST_PACKETS_WAIT });
            // The next file starts after this one's last picture.
            self.file_start = until;
        }
        StoppedFile { outputs: file, until, packets }
    }

    /// Gives `packet` to the files stopped after it was made. Each stream's packets come in order: at
    /// the first from after the stop, the file has all of that stream.
    fn give_rest(&mut self, video: bool, packet: &Packet) {
        self.stopped.retain_mut(|file| {
            // Its thread waits no longer: a stream that sends nothing more would keep it here.
            if Instant::now() >= file.expires {
                return false;
            }
            if packet.time < file.until {
                return file.packets.send((video, packet.clone())).is_ok();
            }
            file.streams.retain(|stream| *stream != (video, packet.track));
            !file.streams.is_empty()
        });
    }

    /// Stops recording once the encoder has ended; the returned file must still be finished (it can
    /// take a moment).
    pub fn take_file(&mut self) -> Option<PendingFile<M>> {
        let path = self.path.take()?;
        (self.paused, self.resuming) = (false, false);
        Some(PendingFile { path, file: self.file.take(), error: self.error.take() })
    }

    /// Keeps the last `seconds` of encoded video and audio in memory, or stops doing so.
    pub fn set_replay(&mut self, seconds: Option<u32>) {
        // Turned on while the encoder already runs (a recording is on): it starts at a keyframe,
        // asked for now. Otherwise it waited for the next one the encoder made by itself, which
        // may never come, and Save Replay found it empty.
        if seconds.is_some() && self.replay.is_none() && self.video_format.is_some() {
            self.keyframe_wanted = true;
        }
        self.replay = seconds.map(|s| Ring::new(s as i64 * TICKS_PER_SECOND));
    }

    /// A copy of the replay buffer, to be saved.
    pub fn replay(&self) -> Result<Replay<M>, String> {
        let empty = || tr!("el búfer de repetición todavía está vacío", "the replay buffer is still empty").to_owned();
        let ring = self.replay.as_ref().filter(|r| !r.video.is_empty()).ok_or_else(empty)?;
        let video_format = self.video_format.clone().ok_or_else(empty)?;
        Ok(Replay {
            video_format,
            audio_format: self.audio_format.clone(),
            video: ring.video.iter().cloned().collect(),
            audio: ring.audio.iter().cloned().collect(),
        })
    }

    /// Set by the encoder before any audio packet.
    pub fn set_audio_format(&mut self, format: Option<Audio<M::Format>>) {
        self.audio_format = format;
    }

    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.keyframe_wanted)
    }

    /// A video packet from the encoder; `video_format` is asked for at the first keyframe,
    /// when the encoder knows its codec data.
    pub fn video(&mut self, packet: Packet, video_format: impl FnOnce() -> Result<M::Format, String>) {
        self.give_rest(true, &packet);
        if packet.key && self.video_format.is_none() {
            match video_format() {
                Ok(format) => self.video_format = Some(format),
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
        // Shown during the pause, or before the stop of the recording before this one, so not for the
        // file. The one asked for may be such a frame too.
        let early = (self.resuming && packet.time < self.resumed)
            || (self.path.is_some() && self.file.is_none() && packet.time < self.file_start);
        self.keyframe_wanted |= early && packet.key;
        // A file that could not be created is not tried again at every keyframe.
        if let (Some(path), None, None, true, false, Some(video)) =
            (&self.path, &self.file, &self.error, packet.key && !early, self.paused, &self.video_format)
        {
            match Paced::create(path, video, self.audio_format.as_ref(), packet.time) {
                Ok(file) => {
                    (self.file, self.file_start, self.file_end, self.resuming) = (Some(file), packet.time, packet.time, false);
                    for audio in std::mem::take(&mut self.pending_audio) {
                        self.write_file(false, &audio);
                    }
                }
                Err(e) => {
                    self.error.get_or_insert(e);
                }
            }
        }
        if self.resuming && packet.key && !early && self.file.is_some() {
            // The pause is taken out: the file goes on from where it stopped.
            self.skipped += packet.time - self.file_end;
            (self.resuming, self.resumed_at) = (false, packet.time);
            self.audio_from.clone_from(&self.audio_end);
            for audio in std::mem::take(&mut self.pending_audio) {
                self.write_file(false, &audio);
            }
        }
        if !self.paused && !self.resuming {
            self.write_file(true, &packet);
            self.file_end = self.file_end.max(packet.time + packet.duration);
        }
        if let Some(ring) = &mut self.replay
            && ring.push_video(packet)
        {
            self.keyframe_wanted = true;
        }
    }

    pub fn audio(&mut self, packets: Vec<Packet>) {
        for packet in packets {
            self.give_rest(false, &packet);
            // Audio comes a little after the video of its time: what was made before the pause
            // is recorded even if it comes after it.
            let paused = (self.paused || self.resuming) && packet.time >= self.paused_from;
            match &self.file {
                // Sound made while paused is not recorded.
                _ if self.paused && paused => {}
                Some(_) if !paused => self.write_file(false, &packet),
                // Resuming: kept for the keyframe the file goes on at.
                Some(_) => self.pending_audio.push_back(packet.clone()),
                None => {
                    self.pending_audio.push_back(packet.clone());
                    // Without a recording waiting for its keyframe, a second is plenty.
                    if self.path.is_none() || self.error.is_some() {
                        while self.pending_audio.front().is_some_and(|p| p.time < packet.time - TICKS_PER_SECOND) {
                            self.pending_audio.pop_front();
                        }
                    }
                }
            }
            if let Some(ring) = &mut self.replay {
                ring.push_audio(packet);
            }
        }
    }

    /// The encoder failed: nothing more will be encoded, for this recording or any later one.
    pub fn record_error(&mut self, error: String) {
        self.error.get_or_insert_with(|| error.clone());
        self.encoder_error.get_or_insert(error);
    }

    /// Why the encoder failed, if it did: the whole session should be stopped.
    pub fn encoder_error(&self) -> Option<&str> {
        self.encoder_error.as_deref()
    }

    /// Writes `packet` to the file, if there is one, with the time pauses took out removed.
    /// Audio from the last pause (coming late) is dropped: it would overlap what came after it. So
    /// is audio after the pause that its track already has sound for: the muxer would place it, and
    /// every later one, after that sound, late for the video. The packet playing where the file goes
    /// on may be kept: some players (Edge) play the packets back to back whatever their times say, so
    /// each track goes on with the packet that keeps the two within half a packet of each other.
    fn write_file(&mut self, video: bool, packet: &Packet) {
        let Some(file) = &self.file else { return };
        if !video && (self.paused_from..=self.resumed_at - AAC_PACKET).contains(&packet.time) {
            return;
        }
        let time = packet.time - self.skipped;
        if !video {
            let track = usize::from(packet.track);
            if track >= self.audio_end.len() {
                self.audio_end.resize(track + 1, i64::MIN);
                self.audio_drift.resize(track + 1, 0);
            }
            // The first since the pause, on a track that had sound before it.
            if let Some(&from) = self.audio_from.get(track)
                && from == self.audio_end[track]
                && from != i64::MIN
            {
                let drift = self.audio_drift[track] + time - from - AAC_PACKET;
                if time <= from || drift < -AAC_PACKET / 2 {
                    return;
                }
                self.audio_drift[track] = drift;
            }
            self.audio_end[track] = self.audio_end[track].max(time);
        }
        let result = if self.skipped == 0 { file.write(video, packet) } else { file.write(video, &Packet { time, ..packet.clone() }) };
        match result {
            Ok(()) => self.file_bytes += packet.data.len() as u64,
            Err(e) => _ = self.error.get_or_insert(e),
        }
    }
}

/// A muxer whose video packets last until the next one, as a frame stays on screen until the next
/// is shown. Frames are skipped when the machine falls behind; with their own fixed durations
/// that time was lost (Media Foundation's fragments keep no start times) and the video ran ahead
/// of the audio. So each video packet is held until the next one comes.
struct Paced<M: Muxer> {
    muxer: M,
    held: Mutex<Option<Packet>>,
}

impl<M: Muxer> Paced<M> {
    fn create(path: &Path, video: &M::Format, audio: Option<&Audio<M::Format>>, start: i64) -> Result<Self, String> {
        Ok(Self { muxer: M::create(path, video, audio, start)?, held: Mutex::new(None) })
    }

    fn write(&self, video: bool, packet: &Packet) -> Result<(), String> {
        if !video {
            return self.muxer.write(false, packet);
        }
        let Some(previous) = self.held.lock().unwrap().replace(packet.clone()) else { return Ok(()) };
        let gap = packet.time - previous.time;
        let duration = if gap > 0 { gap } else { previous.duration };
        self.muxer.write(true, &Packet { duration, ..previous })
    }

    /// Writes the last video packet, with its own duration (unless writing has failed already),
    /// and finishes the file.
    fn finish(self, failed: bool) -> Result<(), String> {
        let last = self.held.into_inner().unwrap().filter(|_| !failed);
        let written = last.map_or(Ok(()), |last| self.muxer.write(true, &last));
        let finished = self.muxer.finish();
        written.and(finished)
    }
}

/// A recording that was stopped, still to be written out.
pub struct PendingFile<M: Muxer> {
    path: PathBuf,
    file: Option<Paced<M>>,
    error: Option<String>,
}

impl<M: Muxer> PendingFile<M> {
    /// Finishes the file. After an error the file is finished too, so it keeps what was
    /// recorded until then, and the error says where it is.
    pub fn finish(self) -> Result<PathBuf, String> {
        let failed = self.error.is_some();
        let finished = self.file.map(|file| file.finish(failed));
        match (self.error, finished) {
            (None, Some(Ok(()))) => Ok(self.path),
            (None, None) => Err(tr!("no se codificó ningún fotograma", "no frame was encoded").to_owned()),
            (Some(e), None) => Err(e),
            // Also when finishing it failed (a muxer that failed to write fails to finish too):
            // the file is there all the same.
            (Some(e), Some(_)) | (None, Some(Err(e))) => Err(kept_in(e, &self.path)),
        }
    }
}

/// How long a stopped file waits for its last packets, which take a few hundredths of a second (or a
/// second, with the GPU held up): an encoder that stopped answering sends none.
const LAST_PACKETS_WAIT: Duration = Duration::from_secs(2);

/// What a stopped file still gets: the packets from before `until` (encoder time), until each of
/// `streams` (video or not, track) has got there.
struct Rest {
    until: i64,
    streams: Vec<(bool, u8)>,
    packets: Sender<(bool, Packet)>,
    expires: Instant,
}

/// A recording that was stopped while the encoder goes on: `packets` ends with its last one.
pub struct StoppedFile<M: Muxer> {
    outputs: Outputs<M>,
    until: i64,
    packets: Receiver<(bool, Packet)>,
}

impl<M: Muxer> StoppedFile<M> {
    /// Writes what comes from before the stop and finishes the file (see `PendingFile::finish`).
    pub fn finish(mut self) -> Option<Result<PathBuf, String>> {
        let end = Instant::now() + LAST_PACKETS_WAIT;
        while let Ok((video, packet)) = self.packets.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if video {
                self.outputs.video(packet, || unreachable!("known since before the stop"));
            } else {
                self.outputs.audio(vec![packet]);
            }
        }
        // The last picture was on screen until the stop, or the pause the file had ended at.
        if !self.outputs.paused
            && !self.outputs.resuming
            && let Some(file) = &mut self.outputs.file
            && let Some(last) = file.held.get_mut().unwrap()
        {
            last.duration = self.until - self.outputs.skipped - last.time;
        }
        self.outputs.take_file().map(PendingFile::finish)
    }
}

/// `error`, saying that what was written until then is in the file at `path`.
fn kept_in(error: String, path: &Path) -> String {
    tr!(
        "{} (lo grabado hasta entonces está en '{}')",
        "{} (what was recorded until then is in '{}')",
        error,
        crate::platform::sys::display_path(path).display()
    )
}

/// The last seconds of encoded packets, starting at a video keyframe so they play on their own.
struct Ring {
    /// 100 ns units.
    length: i64,
    video: VecDeque<Packet>,
    audio: VecDeque<Packet>,
    /// A keyframe was asked for and has not come yet.
    asked: bool,
}

impl Ring {
    fn new(length: i64) -> Self {
        Self { length, video: VecDeque::new(), audio: VecDeque::new(), asked: false }
    }

    /// Keeps `packet`; true if a keyframe should be asked for. Old video goes only a whole
    /// keyframe interval at a time, so an encoder that makes keyframes further apart than it was
    /// told (or none after the first) would have it keep everything: once it holds twice its
    /// length, a keyframe is asked for.
    fn push_video(&mut self, packet: Packet) -> bool {
        if self.video.is_empty() && !packet.key {
            return false;
        }
        let oldest_needed = packet.time - self.length;
        if packet.key {
            self.asked = false;
        }
        self.video.push_back(packet);
        // Drop whole keyframe intervals while the next keyframe still covers `length`.
        while let Some(next) = self.video.iter().skip(1).position(|p| p.key).map(|i| i + 1)
            && self.video[next].time <= oldest_needed
        {
            self.video.drain(..next);
        }
        self.trim_audio();
        // With a later keyframe, the old video goes once that one is old enough.
        let too_long = self.video.front().is_some_and(|first| first.time < oldest_needed - self.length)
            && !self.video.iter().skip(1).any(|p| p.key);
        let ask = too_long && !self.asked;
        self.asked |= ask;
        ask
    }

    fn push_audio(&mut self, packet: Packet) {
        self.audio.push_back(packet);
        self.trim_audio();
    }

    /// Audio that ends before the first video frame is of no use, nor is audio older than `length`.
    fn trim_audio(&mut self) {
        let start = match (self.video.front(), self.audio.back()) {
            (Some(video), _) => video.time - AAC_PACKET,
            (None, Some(audio)) => audio.time - self.length,
            (None, None) => return,
        };
        while self.audio.front().is_some_and(|p| p.time < start) {
            self.audio.pop_front();
        }
    }
}

/// A copy of the replay buffer.
pub struct Replay<M: Muxer> {
    video_format: M::Format,
    audio_format: Option<Audio<M::Format>>,
    video: Vec<Packet>,
    audio: Vec<Packet>,
}

impl<M: Muxer> Replay<M> {
    pub fn save(mut self, path: PathBuf) -> Result<PathBuf, String> {
        let start = self.video[0].time;
        // Each frame lasts until the next, as `Paced` does for a recording.
        for i in 1..self.video.len() {
            let gap = self.video[i].time - self.video[i - 1].time;
            if gap > 0 {
                self.video[i - 1].duration = gap;
            }
        }
        let file = M::create(&path, &self.video_format, self.audio_format.as_ref(), start)?;
        // Interleaved by time, the order a player reads them in.
        let (mut audio, mut video) = (self.audio.iter().peekable(), self.video.iter().peekable());
        loop {
            let is_video = match (audio.peek(), video.peek()) {
                (Some(a), Some(v)) => v.time <= a.time,
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (None, None) => break,
            };
            let packet = if is_video { video.next() } else { audio.next() };
            if let Err(e) = file.write(is_video, packet.expect("peeked")) {
                // Still finished, so the file is not left half written.
                let _ = file.finish();
                return Err(kept_in(e, &path));
            }
        }
        file.finish().map_err(|e| kept_in(e, &path))?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn packet(time: i64, key: bool) -> Packet {
        Packet { data: vec![0; 4].into(), time, duration: 0, key, track: 0 }
    }

    /// 30 fps video with a keyframe every 2 s, and audio every 1024 samples, for `seconds`.
    fn fill(ring: &mut Ring, seconds: i64) {
        let audio_step = 1024 * TICKS_PER_SECOND / 48_000;
        let mut audio = 0;
        for n in 0..seconds * 30 {
            let time = n * TICKS_PER_SECOND / 30;
            while audio <= time {
                ring.push_audio(packet(audio, true));
                audio += audio_step;
            }
            ring.push_video(packet(time, n % 60 == 0));
        }
    }

    /// Records the video packets written, as (time, duration).
    struct Timing(Arc<Mutex<Vec<(i64, i64)>>>);

    impl Muxer for Timing {
        type Format = Arc<Mutex<Vec<(i64, i64)>>>;

        fn create(_: &Path, video: &Self::Format, _: Option<&Audio<Self::Format>>, _: i64) -> Result<Self, String> {
            Ok(Self(video.clone()))
        }

        fn write(&self, video: bool, packet: &Packet) -> Result<(), String> {
            if video {
                self.0.lock().unwrap().push((packet.time, packet.duration));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_late_keyframe_cannot_start_a_cancelled_file() {
        let mut outputs = Outputs::<Timing>::default();
        outputs.set_replay(Some(20));
        let path = PathBuf::from("rec.mp4");
        outputs.start_file(path.clone());
        outputs.audio(vec![packet(0, true)]);
        assert_eq!(outputs.cancel_unstarted_file(), Some(path.clone()));
        outputs.video(packet(0, true), || Ok(Arc::default()));
        assert!(outputs.take_file().is_none());
        assert!(outputs.replay().is_ok());

        outputs.start_file(path.clone());
        outputs.video(packet(TICKS_PER_SECOND, true), || unreachable!());
        assert_eq!(outputs.cancel_unstarted_file(), None);
        assert_eq!(outputs.take_file().unwrap().finish().unwrap(), path);

        outputs.start_file(path);
        outputs.record_error("encoder failed".into());
        assert_eq!(outputs.cancel_unstarted_file(), None);
        assert!(outputs.failed());
        assert_eq!(outputs.take_file().unwrap().finish().unwrap_err(), "encoder failed");
    }

    #[test]
    fn a_frame_lasts_until_the_next_one_when_frames_were_skipped() {
        // 30 fps, but the machine fell behind and frames 3 and 4 were never made: frame 2 is on
        // screen until frame 5. With 1/30 s each, the video lost that time and ran ahead of the audio.
        let step = TICKS_PER_SECOND / 30;
        let frames = [0, 1, 2, 5, 6];
        let expected = vec![(0, step), (step, step), (2 * step, 3 * step), (5 * step, step), (6 * step, step)];
        let video = |outputs: &mut Outputs<Timing>, written: &Arc<Mutex<Vec<(i64, i64)>>>| {
            for n in frames {
                outputs.video(Packet { duration: step, ..packet(n * step, n == 0) }, || Ok(written.clone()));
            }
        };
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<Timing>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        video(&mut outputs, &written);
        outputs.take_file().unwrap().finish().unwrap();
        assert_eq!(*written.lock().unwrap(), expected, "recording");

        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<Timing>::default();
        outputs.set_replay(Some(20));
        video(&mut outputs, &written);
        outputs.replay().unwrap().save(PathBuf::from("replay.mp4")).unwrap();
        assert_eq!(*written.lock().unwrap(), expected, "replay");
    }

    #[test]
    fn the_clock_leaves_out_a_sleep_of_the_computer() {
        let clock = Clock::new();
        let _ = clock.elapsed();
        // Windows' clock counts the time asleep: it jumps by it on waking up.
        clock.move_on(Duration::from_secs(600));
        assert!(clock.elapsed() < Duration::from_secs(1), "{:?}", clock.elapsed());
        // Time goes on from there.
        clock.move_on(Duration::from_millis(500));
        let after = clock.elapsed();
        assert!(after >= Duration::from_millis(500) && after < Duration::from_secs(1), "{after:?}");
    }

    #[test]
    fn replay_keeps_the_last_seconds_from_a_keyframe() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        fill(&mut ring, 60);
        let (first, newest) = (&ring.video[0], ring.video.back().unwrap());
        assert!(first.key, "the replay must start on a keyframe");
        let covered = newest.time - first.time;
        assert!(covered >= 20 * TICKS_PER_SECOND, "only {covered} covered");
        assert!(covered < 22 * TICKS_PER_SECOND, "{covered} kept: more than one keyframe interval too many");
        // From the packet that is playing at the first frame on.
        assert!(ring.audio[0].time >= first.time - AAC_PACKET, "audio from before the first frame was kept");
        assert!(ring.audio[0].time <= first.time, "audio at the start is missing");
    }

    #[test]
    fn replay_shorter_than_its_length_keeps_everything() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        fill(&mut ring, 5);
        assert_eq!(ring.video.len(), 150);
        assert_eq!(ring.video[0].time, 0);
    }

    #[test]
    fn replay_asks_for_a_keyframe_when_none_comes() {
        // An encoder that made no keyframe after the first: the buffer held all of it, for as long
        // as it ran (gigabytes an hour).
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut asked = Vec::new();
        for n in 0..60 * 30 {
            outputs.video(packet(n * TICKS_PER_SECOND / 30, n == 0), || Ok(written.clone()));
            if outputs.take_keyframe_request() {
                asked.push(n);
            }
        }
        // Once, when it held twice its length, until a keyframe comes.
        assert_eq!(asked, [40 * 30 + 1]);
        // The keyframe it asked for, and its length after it: the buffer is back to its length.
        for n in 60 * 30..81 * 30 {
            outputs.video(packet(n * TICKS_PER_SECOND / 30, n == 60 * 30), || unreachable!());
        }
        let ring = outputs.replay.as_ref().unwrap();
        assert_eq!(ring.video[0].time, 60 * TICKS_PER_SECOND);
        assert!(!outputs.take_keyframe_request());
    }

    #[test]
    fn a_replay_buffer_turned_on_during_a_recording_asks_for_a_keyframe() {
        // An encoder that makes only the keyframes asked for.
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.take_keyframe_request());
        let mut key = true;
        for n in 0..100 * 30 {
            if n == 10 * 30 {
                outputs.set_replay(Some(20));
            }
            outputs.video(packet(n * TICKS_PER_SECOND / 30, std::mem::take(&mut key)), || Ok(written.clone()));
            key = outputs.take_keyframe_request();
        }
        let replay = outputs.replay().expect("the replay buffer stayed empty");
        assert!(replay.video[0].key && replay.video[0].time <= 80 * TICKS_PER_SECOND, "it keeps at least its length");
        // Turned on before the encoder made anything: its first frame is a keyframe anyway.
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        assert!(!outputs.take_keyframe_request());
    }

    #[test]
    fn replay_starts_at_the_first_keyframe() {
        let mut ring = Ring::new(20 * TICKS_PER_SECOND);
        ring.push_video(packet(0, false));
        ring.push_video(packet(1, false));
        assert!(ring.video.is_empty());
        ring.push_video(packet(2, true));
        assert_eq!(ring.video.len(), 1);
    }

    /// Records what would be written, as (video, time relative to the file's start).
    struct FakeMuxer {
        start: i64,
        written: Arc<Mutex<Vec<(bool, i64)>>>,
    }

    impl Muxer for FakeMuxer {
        type Format = Arc<Mutex<Vec<(bool, i64)>>>;

        fn create(_: &Path, video: &Self::Format, _: Option<&Audio<Self::Format>>, start: i64) -> Result<Self, String> {
            Ok(Self { start, written: video.clone() })
        }

        fn write(&self, video: bool, packet: &Packet) -> Result<(), String> {
            let time = packet.time - self.start;
            if time >= 0 {
                self.written.lock().unwrap().push((video, time));
            }
            Ok(())
        }

        fn finish(self) -> Result<(), String> {
            Ok(())
        }
    }

    /// What a `Broken` muxer was asked to do, and what fails.
    #[derive(Default)]
    struct Calls {
        creates: usize,
        finished: bool,
        fail_create: bool,
        fail_write: bool,
        /// Finishing fails, as it does for the real muxers after a failed write.
        fail_finish: bool,
    }

    /// A muxer whose file cannot be created or written, as set in its `Calls`.
    struct Broken(Arc<Mutex<Calls>>);

    impl Muxer for Broken {
        type Format = Arc<Mutex<Calls>>;

        fn create(_: &Path, calls: &Self::Format, _: Option<&Audio<Self::Format>>, _: i64) -> Result<Self, String> {
            let mut c = calls.lock().unwrap();
            c.creates += 1;
            if c.fail_create { Err("cannot create".into()) } else { Ok(Self(calls.clone())) }
        }

        fn write(&self, _: bool, _: &Packet) -> Result<(), String> {
            if self.0.lock().unwrap().fail_write { Err("disk full".into()) } else { Ok(()) }
        }

        fn finish(self) -> Result<(), String> {
            let mut c = self.0.lock().unwrap();
            c.finished = true;
            if c.fail_finish { Err("cannot finish".into()) } else { Ok(()) }
        }
    }

    #[test]
    fn a_file_that_cannot_be_created_fails_the_recording_once() {
        let calls = Arc::new(Mutex::new(Calls { fail_create: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        assert!(outputs.failed(), "the app must hear of it while recording");
        // 10 s: a packet of each every 0.1 s, a keyframe every second.
        for n in 1..100 {
            outputs.audio(vec![packet(n * TICKS_PER_SECOND / 10, true)]);
            outputs.video(packet(n * TICKS_PER_SECOND / 10, n % 10 == 0), || unreachable!());
        }
        assert_eq!(calls.lock().unwrap().creates, 1, "not tried again at every keyframe");
        assert!(outputs.pending_audio.len() < 20, "audio is not kept for a file that will not come");
        assert!(outputs.take_file().unwrap().finish().is_err());
    }

    #[test]
    fn a_recording_that_fails_is_still_finished() {
        let calls = Arc::new(Mutex::new(Calls { fail_finish: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        assert!(!outputs.failed());
        calls.lock().unwrap().fail_write = true;
        outputs.video(packet(10, false), || unreachable!());
        assert!(outputs.failed());
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(calls.lock().unwrap().finished, "the file keeps what was recorded until then");
        assert!(error.contains("disk full") && error.contains("rec.mp4"), "{error}");
    }

    #[test]
    fn audio_waiting_for_the_first_keyframe_reports_a_write_failure() {
        let calls = Arc::new(Mutex::new(Calls { fail_write: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.audio(vec![packet(0, true)]);
        outputs.video(packet(0, true), || Ok(calls.clone()));
        // The first video packet is held until the next frame. Only the buffered audio has
        // reached the muxer, and its error must already stop the recording.
        assert!(outputs.failed(), "the buffered audio write failed without telling the app");
        // Even a transient failure must not be reported as a successful save later.
        calls.lock().unwrap().fail_write = false;
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(error.contains("disk full") && error.contains("rec.mp4"), "{error}");
        assert!(calls.lock().unwrap().finished, "the partial file is still finalized");
    }

    #[test]
    fn a_replay_that_fails_to_write_is_still_finished() {
        let calls = Arc::new(Mutex::new(Calls { fail_finish: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.set_replay(Some(20));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        calls.lock().unwrap().fail_write = true;
        let error = outputs.replay().unwrap().save(PathBuf::from("replay.mp4")).unwrap_err();
        assert!(calls.lock().unwrap().finished);
        assert!(error.contains("disk full") && error.contains("replay.mp4"), "the error does not say where it is: {error}");
    }

    #[test]
    fn a_recording_that_cannot_be_finished_says_where_it_is() {
        // Written whole, but it could not be made a regular MP4: it is there all the same.
        let calls = Arc::new(Mutex::new(Calls { fail_finish: true, ..Calls::default() }));
        let mut outputs = Outputs::<Broken>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(0, true), || Ok(calls.clone()));
        outputs.video(packet(10, false), || unreachable!());
        assert!(!outputs.failed());
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(error.contains("cannot finish") && error.contains("rec.mp4"), "{error}");
    }

    #[test]
    fn a_recording_starts_at_the_next_keyframe_with_the_audio_since_then() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        // Running for the replay buffer before the recording is asked for.
        outputs.video(packet(0, true), || Ok(written.clone()));
        outputs.audio(vec![packet(5, true)]);
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.take_keyframe_request(), "a new recording must ask for a keyframe");
        assert!(!outputs.take_keyframe_request(), "the request is taken once");
        outputs.audio(vec![packet(15, true)]);
        outputs.video(packet(10, false), || unreachable!());
        outputs.video(packet(20, true), || unreachable!());
        outputs.audio(vec![packet(25, true)]);
        let file = outputs.take_file().expect("a recording was started");
        assert_eq!(file.finish().unwrap(), PathBuf::from("rec.mp4"));
        // Nothing before the keyframe at 20 reaches the file (the audio at 5 and 15 is older);
        // the rest is written relative to it (the frame once the next one, or the end, comes).
        assert_eq!(*written.lock().unwrap(), vec![(false, 5), (true, 0)]);
    }

    #[test]
    fn the_file_size_counts_what_reaches_the_file() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.video(packet(0, true), || Ok(written.clone()));
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.video(packet(10, false), || unreachable!());
        assert_eq!(outputs.file_bytes(), 0, "nothing before the keyframe is in the file");
        outputs.video(packet(20, true), || unreachable!());
        outputs.audio(vec![packet(25, true)]);
        assert_eq!(outputs.file_bytes(), 8);
        outputs.take_file().unwrap().finish().unwrap();
        outputs.start_file(PathBuf::from("next.mp4"));
        assert_eq!(outputs.file_bytes(), 0, "a new recording starts from nothing");
    }

    #[test]
    fn a_recording_stopped_with_the_replay_buffer_on_has_all_from_before_the_stop() {
        // The encoder is 8 frames behind, and the sound of the two tracks 2 and 4.
        let step = TICKS_PER_SECOND / 30;
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_audio_format(Some(Audio { format: written.clone(), tracks: 2 }));
        outputs.set_replay(Some(20));
        outputs.start_file(PathBuf::from("rec.mp4"));
        let run = |outputs: &mut Outputs<FakeMuxer>, from: i64, to: i64| {
            for n in from..to {
                for (track, late) in [(0, 2), (1, 4)] {
                    outputs.audio(vec![Packet { track, ..packet((n - late) * step, true) }]);
                }
                if n >= 8 {
                    // The key frame at 55 is from before the stop, but comes after the next one has started.
                    outputs.video(Packet { duration: step, ..packet((n - 8) * step, [8, 63, 68].contains(&n)) }, || Ok(written.clone()));
                }
            }
        };
        let taken = |video: bool| -> Vec<i64> { written.lock().unwrap().iter().filter(|w| w.0 == video).map(|w| w.1 / step).collect() };
        run(&mut outputs, 0, 60);
        let stopped = outputs.stop_file(at(60));
        // The next one starts at once, at frame 60, while the first still waits for its end.
        let first = std::mem::take(&mut *written.lock().unwrap());
        outputs.start_file(PathBuf::from("next.mp4"));
        run(&mut outputs, 60, 120);
        assert!(outputs.stopped.is_empty(), "everything it waited for has come");
        outputs.take_file().unwrap().finish().unwrap();
        assert_eq!(taken(true), (0..52).collect::<Vec<_>>(), "the next one");
        let mut sound = taken(false);
        sound.sort();
        assert_eq!(sound, (0..112).map(|n| n / 2).chain([56, 57]).collect::<Vec<_>>(), "its sound");
        *written.lock().unwrap() = first;
        assert_eq!(stopped.finish().unwrap().unwrap(), PathBuf::from("rec.mp4"));
        assert_eq!(taken(true), (0..60).collect::<Vec<_>>(), "all from before the stop, and nothing from after it");
        sound = taken(false);
        sound.sort();
        assert_eq!(sound, (0..120).map(|n| n / 2).collect::<Vec<_>>());
    }

    #[test]
    fn the_last_picture_of_a_stopped_recording_ends_at_the_stop_or_the_pause() {
        let step = TICKS_PER_SECOND / 30;
        for (paused, last) in [(false, step / 2), (true, step)] {
            let written = Arc::new(Mutex::new(Vec::new()));
            let mut outputs = Outputs::<Timing>::default();
            // A track that never sends anything.
            outputs.set_audio_format(Some(Audio { format: written.clone(), tracks: 1 }));
            outputs.start_file(PathBuf::from("rec.mp4"));
            for n in 0..2 {
                outputs.video(Packet { duration: step, ..packet(n * step, n == 0) }, || Ok(written.clone()));
            }
            outputs.set_file_paused(paused, at(1));
            let stopped = outputs.stop_file(at(1) + at(1) / 2);
            // The encoder has nothing more for it: it stopped answering, or ended.
            let goes_on = (!paused).then_some(outputs);
            stopped.finish().unwrap().unwrap();
            assert_eq!(*written.lock().unwrap(), [(0, step), (step, last)]);
            if let Some(mut outputs) = goes_on {
                outputs.video(packet(2 * step, false), || unreachable!());
                assert!(outputs.stopped.is_empty(), "nothing is kept for a file that is finished");
            }
        }
    }

    #[test]
    fn a_recording_without_frames_is_an_error() {
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.take_file().unwrap().finish().is_err());
        assert!(outputs.take_file().is_none(), "the file is handed out once");
    }

    #[test]
    fn a_saved_replay_is_interleaved_by_time() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        assert!(outputs.replay().is_err(), "nothing to save yet");
        outputs.video(packet(100, true), || Ok(written.clone()));
        outputs.audio(vec![packet(90, true), packet(110, true)]);
        outputs.video(packet(120, false), || unreachable!());
        let replay = outputs.replay().unwrap();
        thread::spawn(move || replay.save(PathBuf::from("replay.mp4")).unwrap()).join().unwrap();
        assert_eq!(*written.lock().unwrap(), vec![(true, 0), (false, 10), (true, 20)]);
    }

    /// The time of frame `n` at 30 fps.
    fn at(n: i64) -> Duration {
        Duration::from_nanos((n * (TICKS_PER_SECOND / 30) * 100) as u64)
    }

    /// 30 fps video (a keyframe every 2 s, or when asked for) and audio every 1/30 s, from `from`
    /// to `to` seconds, given to `outputs`.
    fn feed(outputs: &mut Outputs<FakeMuxer>, written: &Arc<Mutex<Vec<(bool, i64)>>>, from: i64, to: i64) {
        let step = TICKS_PER_SECOND / 30;
        for n in from * 30..to * 30 {
            outputs.audio(vec![Packet { duration: step, ..packet(n * step, true) }]);
            let key = n % 60 == 0 || outputs.take_keyframe_request();
            outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(written.clone()));
        }
    }

    #[test]
    fn audio_made_before_a_pause_and_coming_after_it_is_recorded() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        let step = TICKS_PER_SECOND / 30;
        outputs.video(Packet { duration: step, ..packet(0, true) }, || Ok(written.clone()));
        outputs.video(Packet { duration: step, ..packet(step, false) }, || unreachable!());
        outputs.set_file_paused(true, Duration::ZERO);
        // Made before the video stopped, and after.
        outputs.audio(vec![packet(step, true), packet(2 * step, true)]);
        outputs.set_file_paused(false, Duration::ZERO);
        // Late, from the pause, and then the file goes on.
        outputs.audio(vec![packet(3 * step, true)]);
        outputs.video(Packet { duration: step, ..packet(10 * step, true) }, || unreachable!());
        outputs.audio(vec![packet(5 * step, true), packet(10 * step, true)]);
        let audio: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| !*v).map(|(_, t)| *t).collect();
        assert_eq!(audio, [step, 2 * step], "before the pause, and where the file goes on");
    }

    #[test]
    fn a_pause_while_the_encoder_is_behind_does_not_delay_the_sound() {
        // The encoder is 8 frames behind at the pause, so the file already holds sound from after
        // its last frame; at the resume it has caught up, and the file goes on at that frame.
        let step = TICKS_PER_SECOND / 30;
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        let audio = |outputs: &mut Outputs<FakeMuxer>, n: i64| outputs.audio(vec![packet(n * step, true)]);
        let video = |outputs: &mut Outputs<FakeMuxer>, n: i64, key| outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(written.clone()));
        for n in 0..30 {
            audio(&mut outputs, n);
            if n >= 8 {
                video(&mut outputs, n - 8, n == 8);
            }
        }
        // The file's video ends at frame 22 and its sound at 30.
        outputs.set_file_paused(true, at(30));
        outputs.set_file_paused(false, at(30));
        for n in 60..90 {
            audio(&mut outputs, n);
            video(&mut outputs, n, n == 60);
        }
        let times: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| !*v).map(|(_, t)| *t / step).collect();
        // Each once and in order: a muxer places a sound that overlaps the one before after it,
        // and every later one with it.
        assert_eq!(times, (0..52).collect::<Vec<_>>());
    }

    #[test]
    fn a_pause_only_skips_sound_already_written_on_that_track() {
        let step = TICKS_PER_SECOND / 30;
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_audio_format(Some(Audio { format: written.clone(), tracks: 3 }));
        outputs.start_file(PathBuf::from("rec.mp4"));
        let audio = |track, n| Packet { track, duration: step, ..packet(n * step, true) };
        outputs.video(Packet { duration: step, ..packet(0, true) }, || Ok(written.clone()));
        outputs.audio(vec![audio(0, 0), audio(1, 0), audio(2, 0)]);
        // Only the first track got ahead of the video before the pause.
        outputs.audio(vec![audio(0, 1)]);
        outputs.set_file_paused(true, at(2));
        outputs.audio(vec![audio(1, 1), audio(2, 1)]);
        outputs.set_file_paused(false, at(10));
        outputs.video(Packet { duration: step, ..packet(10 * step, true) }, || unreachable!());
        outputs.audio(vec![audio(0, 10), audio(1, 10), audio(2, 10)]);
        let times: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| !*v).map(|(_, t)| *t / step).collect();
        assert_eq!(times, [0, 0, 0, 1, 1, 1]);
    }

    #[test]
    fn a_pause_right_after_the_first_frame_does_not_delay_the_sound() {
        // The encoder takes 10 frames' time to make the first, whose sound waits for it.
        let step = TICKS_PER_SECOND / 30;
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.audio((0..10).map(|n| packet(n * step, true)).collect());
        let video = |outputs: &mut Outputs<FakeMuxer>, n: i64, key| outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(written.clone()));
        video(&mut outputs, 0, true);
        outputs.set_file_paused(true, at(30));
        outputs.set_file_paused(false, at(30));
        for n in 60..90 {
            outputs.audio(vec![packet(n * step, true)]);
            video(&mut outputs, n, n == 60);
        }
        let times: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| !*v).map(|(_, t)| *t / step).collect();
        // Each once and in order, as above.
        assert_eq!(times, (0..31).collect::<Vec<_>>());
    }

    #[test]
    fn pauses_do_not_move_sound_played_back_to_back() {
        // At 60 fps, 16 frames last 12 and a half AAC packets: some players (Edge) ignore the odd
        // step each pause leaves in the times, so the number of packets has to keep up.
        let ticks = |samples: i64| samples * TICKS_PER_SECOND / 48_000;
        for first in [0, 12_800] {
            let written = Arc::new(Mutex::new(Vec::new()));
            let mut outputs = Outputs::<FakeMuxer>::default();
            outputs.start_file(PathBuf::from("rec.mp4"));
            for n in 0..40 {
                let start = first + n * 25_600;
                outputs.set_file_paused(false, Duration::ZERO);
                outputs.video(Packet { duration: ticks(12_800), ..packet(ticks(start), true) }, || Ok(written.clone()));
                // With the packet playing at the resume, as the mixer never stops.
                let sound = start / 1024 * 1024;
                for sample in (sound..start + 12_800).step_by(1024) {
                    outputs.audio(vec![Packet { duration: ticks(1024), ..packet(ticks(sample), true) }]);
                }
                outputs.set_file_paused(true, Duration::ZERO);
            }
            let written = written.lock().unwrap();
            let times: Vec<_> = written.iter().filter(|(v, _)| !*v).map(|(_, t)| *t).collect();
            assert!(times.len().abs_diff(500) <= 1);
            for (n, time) in (0..).zip(&times) {
                let drift = times[0] + ticks(n * 1024) - time;
                assert!(drift.abs() <= ticks(512) + 100, "packet {n} is off by {drift} ticks");
            }
        }
    }

    #[test]
    fn a_pause_is_left_out_of_the_file_but_not_out_of_the_replay_buffer() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        outputs.start_file(PathBuf::from("rec.mp4"));
        feed(&mut outputs, &written, 0, 2);
        outputs.set_file_paused(true, at(60));
        assert!(outputs.file_paused());
        feed(&mut outputs, &written, 2, 5);
        let frames = |n: i64| Duration::from_nanos((n * (TICKS_PER_SECOND / 30) * 100) as u64);
        assert_eq!(outputs.recorded(), frames(60), "the timer stops while paused");
        // At 5 s, between keyframes: the file goes on at the one asked for.
        outputs.set_file_paused(false, at(150));
        feed(&mut outputs, &written, 5, 7);
        assert_eq!(outputs.recorded(), frames(120));
        outputs.take_file().unwrap().finish().unwrap();
        let written = written.lock().unwrap();
        let video: Vec<i64> = written.iter().filter(|(v, _)| *v).map(|(_, t)| *t).collect();
        let audio: Vec<i64> = written.iter().filter(|(v, _)| !*v).map(|(_, t)| *t).collect();
        // 4 s of frames, one after the other with no gap where the pause was, in both streams.
        let step = TICKS_PER_SECOND / 30;
        assert_eq!(video, (0..120).map(|n| n * step).collect::<Vec<_>>());
        assert!(audio.windows(2).all(|w| w[1] - w[0] == step), "a gap or overlap in the audio");
        assert!(*audio.last().unwrap() >= 119 * step - step);
        // The replay buffer has all 7 s, from a keyframe.
        let replay = outputs.replay().unwrap();
        assert_eq!(replay.video.len(), 210);
    }

    #[test]
    fn an_encoder_that_failed_fails_the_replay_buffer_and_every_later_recording() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        feed(&mut outputs, &written, 0, 1);
        outputs.record_error("the GPU could not convert the picture".into());
        assert!(outputs.encoder_error().is_some(), "the replay buffer alone must hear of it too");
        // No frame will come: a recording started now must say why, not 'no frame was encoded'.
        outputs.start_file(PathBuf::from("rec.mp4"));
        assert!(outputs.failed());
        let error = outputs.take_file().unwrap().finish().unwrap_err();
        assert!(error.contains("GPU"), "{error}");
    }

    #[test]
    fn saving_a_replay_does_not_copy_what_was_encoded() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.set_replay(Some(20));
        feed(&mut outputs, &written, 0, 1);
        let replay = outputs.replay().unwrap();
        let ring = outputs.replay.as_ref().unwrap();
        // Taken under the lock the encoders need: it must be quick even for minutes of video.
        assert_eq!(replay.video[0].data.as_ptr(), ring.video[0].data.as_ptr());
        assert_eq!(replay.audio[0].data.as_ptr(), ring.audio[0].data.as_ptr());
    }

    #[test]
    fn nothing_shown_during_a_pause_is_recorded_when_the_encoder_is_behind() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        let step = TICKS_PER_SECOND / 30;
        // The encoder hands each frame over 4 frames late, so the request reaches it 4 frames
        // before the one it is made at, and it makes a keyframe every 60 frames anyway.
        let mut asked = Vec::new();
        for now in 0..100i64 {
            match now {
                30 => outputs.set_file_paused(true, at(now)),
                64 => outputs.set_file_paused(false, at(now)),
                _ => {}
            }
            let n = now - 4;
            if n < 0 {
                continue;
            }
            if outputs.take_keyframe_request() {
                asked.push(n);
            }
            let key = n % 60 == 0 || asked.last() == Some(&n);
            outputs.audio(vec![Packet { duration: step, ..packet(now * step, true) }]);
            outputs.video(Packet { duration: step, ..packet(n * step, key) }, || Ok(written.clone()));
        }
        // Up to the pause, then from the resume on: frame 64, where frame 60 is a keyframe too.
        assert_eq!((outputs.paused_from / step, outputs.resumed_at / step), (26, 64));
        // Paused and resumed before its first frame: that is not one from the pause either.
        outputs.start_file(PathBuf::from("rec.mp4"));
        outputs.set_file_paused(true, at(100));
        outputs.set_file_paused(false, at(130));
        for n in [120, 130] {
            outputs.video(Packet { duration: step, ..packet(n * step, true) }, || unreachable!());
        }
        assert_eq!(outputs.file_start / step, 130);
    }

    #[test]
    fn pausing_again_before_the_file_goes_on_takes_the_pause_out_once() {
        let written = Arc::new(Mutex::new(Vec::new()));
        let mut outputs = Outputs::<FakeMuxer>::default();
        outputs.start_file(PathBuf::from("rec.mp4"));
        feed(&mut outputs, &written, 0, 2);
        outputs.set_file_paused(true, at(60));
        feed(&mut outputs, &written, 2, 5);
        // Resumed and paused again before the keyframe the file would go on at.
        outputs.set_file_paused(false, at(150));
        outputs.set_file_paused(true, at(150));
        feed(&mut outputs, &written, 5, 8);
        let frames = |n: i64| Duration::from_nanos((n * (TICKS_PER_SECOND / 30) * 100) as u64);
        assert_eq!(outputs.recorded(), frames(60), "still 2 s while paused");
        outputs.set_file_paused(false, at(240));
        feed(&mut outputs, &written, 8, 10);
        assert_eq!(outputs.recorded(), frames(120));
        outputs.take_file().unwrap().finish().unwrap();
        let step = TICKS_PER_SECOND / 30;
        let video: Vec<i64> = written.lock().unwrap().iter().filter(|(v, _)| *v).map(|(_, t)| *t).collect();
        assert_eq!(video, (0..120).map(|n| n * step).collect::<Vec<_>>());
    }
}
