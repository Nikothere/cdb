//! The sound played when somebody is pinged: the three that come with the
//! app, the ones the user added, and playing either at the chosen volume.
//!
//! Everything is decoded here to plain 16-bit samples, volume applied, and
//! handed to the system as a WAV. On Windows that is `PlaySound`; on Linux it
//! is whichever of the usual command-line players is installed. Linking an
//! audio library instead would add a shared library to the Linux build, and
//! a copy that updated itself onto a machine without it would not start.

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// The largest file accepted as a sound. Far more than a notification needs,
/// and little enough to read into memory without a thought.
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

/// How much of a sound is played. A whole song can be added; it is still
/// only a notification.
const MAX_SECONDS: usize = 10;

/// What the file dialog offers, and what this build can decode.
pub const EXTENSIONS: &[&str] = &["wav", "mp3", "ogg", "flac"];

struct Builtin {
    id: &'static str,
    name: &'static str,
    data: &'static [u8],
}

const BUILTIN: &[Builtin] = &[
    Builtin {
        id: "builtin:osu-hitsound-1",
        name: "osu! hitsound 1",
        data: include_bytes!("../sounds/osu-hitsound-1.wav"),
    },
    Builtin {
        id: "builtin:osu-hitsound-2",
        name: "osu! hitsound 2",
        data: include_bytes!("../sounds/osu-hitsound-2.wav"),
    },
    Builtin {
        id: "builtin:amenbreak",
        name: "Amen break",
        data: include_bytes!("../sounds/amenbreak.wav"),
    },
];

/// What a sound the user added is called in the config: this, then the name
/// of its file in [`user_dir`].
const FILE_PREFIX: &str = "file:";

/// The sound a fresh config starts with.
pub const DEFAULT_ID: &str = "builtin:osu-hitsound-1";

/// One sound the Settings tab offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sound {
    pub id: String,
    pub name: String,
    pub builtin: bool,
}

/// Where added sounds are kept: copied, so moving or deleting the original
/// does not silence the app.
fn user_dir() -> PathBuf {
    crate::config::config_dir().join("sounds")
}

/// Every sound there is: the ones that came with the app, then the user's.
pub fn list() -> Vec<Sound> {
    list_in(&user_dir())
}

fn list_in(dir: &Path) -> Vec<Sound> {
    let mut sounds: Vec<Sound> = BUILTIN
        .iter()
        .map(|sound| Sound { id: sound.id.into(), name: sound.name.into(), builtin: true })
        .collect();
    let mut added: Vec<Sound> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| extension(Path::new(name)).is_some())
        .map(|name| Sound {
            id: format!("{FILE_PREFIX}{name}"),
            name: Path::new(&name).file_stem().unwrap_or_default().to_string_lossy().into_owned(),
            builtin: false,
        })
        .collect();
    added.sort_by_key(|sound| sound.name.to_lowercase());
    sounds.extend(added);
    sounds
}

/// `id` if there still is such a sound, and the default one otherwise: the
/// config may name a file that has since been deleted.
pub fn known_or_default(id: &str) -> String {
    let known = list().into_iter().any(|sound| sound.id == id);
    if known { id.to_string() } else { DEFAULT_ID.to_string() }
}

/// The file's extension in lower case, if it is one that can be played.
fn extension(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_lowercase();
    EXTENSIONS.contains(&ext.as_str()).then_some(ext)
}

/// Copies a file the user picked in among their sounds, and says what it is
/// called from now on. Decoded first, so what ends up in the list plays.
pub fn add(path: &Path) -> Result<String> {
    add_to(path, &user_dir())
}

fn add_to(path: &Path, dir: &Path) -> Result<String> {
    let Some(ext) = extension(path) else {
        bail_tr!("only WAV, MP3, OGG and FLAC files can be used", "подходят только файлы WAV, MP3, OGG и FLAC", "підходять лише файли WAV, MP3, OGG та FLAC", "mogu se koristiti samo WAV, MP3, OGG i FLAC");
    };
    let size = std::fs::metadata(path)
        .with_context(|| tr!("could not read {}", "не удалось прочитать {}", "не вдалося прочитати {}", "nije moguće pročitati {}", path.display()))?
        .len();
    if size > MAX_FILE_BYTES {
        bail_tr!("the file is larger than {} MB", "файл больше {} МБ", "файл більший за {} МБ", "datoteka je veća od {} MB", MAX_FILE_BYTES / 1024 / 1024);
    }
    let data = std::fs::read(path)
        .with_context(|| tr!("could not read {}", "не удалось прочитать {}", "не вдалося прочитати {}", "nije moguće pročitati {}", path.display()))?;
    decode(&data, &ext)?;

    std::fs::create_dir_all(dir)
        .with_context(|| tr!("could not write {}", "не удалось записать {}", "не вдалося записати {}", "nije moguće upisati {}", dir.display()))?;
    // These would be read back as a path (see `user_file`).
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().replace(['/', '\\', ':'], "_");
    // Two different files may well share a name; neither replaces the other.
    let name = (1..)
        .map(|n| if n == 1 { format!("{stem}.{ext}") } else { format!("{stem} ({n}).{ext}") })
        .find(|name| !dir.join(name).exists())
        .expect("an unused name");
    let target = dir.join(&name);
    std::fs::write(&target, &data)
        .with_context(|| tr!("could not write {}", "не удалось записать {}", "не вдалося записати {}", "nije moguće upisati {}", target.display()))?;
    Ok(format!("{FILE_PREFIX}{name}"))
}

/// The file behind an added sound. `None` for a built-in one, and for
/// anything that is not a plain file name - the id comes from a config file
/// anybody can edit, and must not lead out of the folder.
fn user_file(id: &str, dir: &Path) -> Option<PathBuf> {
    let name = id.strip_prefix(FILE_PREFIX)?;
    let plain = Path::new(name).file_name()? == std::ffi::OsStr::new(name);
    (plain && !name.contains(['/', '\\', ':'])).then(|| dir.join(name))
}

/// Deletes a sound the user added. The original they picked is untouched.
pub fn remove(id: &str) -> Result<()> {
    if let Some(path) = user_file(id, &user_dir()) {
        std::fs::remove_file(&path)
            .with_context(|| tr!("could not delete {}", "не удалось удалить {}", "не вдалося видалити {}", "nije moguće obrisati {}", path.display()))?;
    }
    Ok(())
}

/// A decoded sound: interleaved 16-bit samples, one or two channels.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pcm {
    rate: u32,
    channels: u16,
    samples: Vec<i16>,
}

fn load(id: &str) -> Result<Pcm> {
    if let Some(sound) = BUILTIN.iter().find(|sound| sound.id == id) {
        return decode(sound.data, "wav");
    }
    let path = user_file(id, &user_dir())
        .with_context(|| tr!("there is no such sound", "такого звука нет", "такого звуку немає", "takav zvuk ne postoji"))?;
    let data = std::fs::read(&path)
        .with_context(|| tr!("could not read {}", "не удалось прочитать {}", "не вдалося прочитати {}", "nije moguće pročitati {}", path.display()))?;
    decode(&data, &extension(&path).unwrap_or_default())
}

fn decode(data: &[u8], ext: &str) -> Result<Pcm> {
    let unreadable = || tr!("this is not a sound that can be played", "этот файл не удалось распознать как звук", "цей файл не вдалося розпізнати як звук", "ovaj zvuk nije moguće pustiti");
    let stream = MediaSourceStream::new(Box::new(Cursor::new(data.to_vec())), Default::default());
    let mut hint = Hint::new();
    hint.with_extension(ext);
    let mut format = symphonia::default::get_probe()
        .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default())
        // The decoder's own words ("no suitable format reader") help nobody.
        .map_err(|_| anyhow!(unreadable()))?
        .format;
    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .with_context(unreadable)?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|_| anyhow!(unreadable()))?;

    let mut pcm = Pcm { rate: 0, channels: 0, samples: Vec::new() };
    // An error from here on ends the sound rather than refusing it: the end
    // of the file is reported as one, and a truncated MP3 is still an MP3.
    while let Ok(packet) = format.next_packet() {
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let from = spec.channels.count();
        if from == 0 || spec.rate == 0 {
            break;
        }
        if pcm.rate == 0 {
            pcm.rate = spec.rate;
            pcm.channels = from.min(2) as u16;
        } else if pcm.rate != spec.rate || from < usize::from(pcm.channels) {
            break;
        }
        let mut buffer = SampleBuffer::<i16>::new(decoded.capacity() as u64, spec);
        buffer.copy_interleaved_ref(decoded);
        // Surround is played as its front pair, which comes first.
        for frame in buffer.samples().chunks_exact(from) {
            pcm.samples.extend_from_slice(&frame[..usize::from(pcm.channels)]);
        }
        let limit = pcm.rate as usize * usize::from(pcm.channels) * MAX_SECONDS;
        if pcm.samples.len() >= limit {
            pcm.samples.truncate(limit);
            break;
        }
    }
    if pcm.samples.is_empty() {
        bail_tr!("this is not a sound that can be played", "этот файл не удалось распознать как звук", "цей файл не вдалося розпізнати як звук", "ovaj zvuk nije moguće pustiti");
    }
    Ok(pcm)
}

/// `pcm` at `volume` (0 to 1) as a complete WAV file.
fn to_wav(pcm: &Pcm, volume: f32) -> Vec<u8> {
    // Squared, because loudness is not heard linearly: otherwise the lower
    // half of the slider would do next to nothing.
    let gain = volume.clamp(0.0, 1.0).powi(2);
    let data_len = (pcm.samples.len() * 2) as u32;
    let align = pcm.channels * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&pcm.channels.to_le_bytes());
    out.extend_from_slice(&pcm.rate.to_le_bytes());
    out.extend_from_slice(&(pcm.rate * u32::from(align)).to_le_bytes());
    out.extend_from_slice(&align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for sample in &pcm.samples {
        out.extend_from_slice(&((f32::from(*sample) * gain) as i16).to_le_bytes());
    }
    out
}

struct Request {
    id: String,
    volume: f32,
    /// Told why nothing was heard. Only the Test button asks: a ping whose
    /// sound fails is not worth a line in the chat every time.
    on_error: Option<Box<dyn FnOnce(String) + Send>>,
}

/// Plays sounds on a thread of its own, one at a time: a new one cuts off
/// whatever is still playing, so a burst of pings does not queue up.
pub struct Player {
    tx: mpsc::Sender<Request>,
}

impl Player {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel::<Request>();
        std::thread::spawn(move || run(rx));
        Self { tx }
    }

    pub fn play(&self, id: &str, volume: f32) {
        let _ = self.tx.send(Request { id: id.into(), volume, on_error: None });
    }

    /// The same, saying so if it did not work.
    pub fn test(&self, id: &str, volume: f32, on_error: impl FnOnce(String) + Send + 'static) {
        let _ = self.tx.send(Request {
            id: id.into(),
            volume,
            on_error: Some(Box::new(on_error)),
        });
    }
}

fn run(rx: mpsc::Receiver<Request>) {
    let mut output = output::Output::default();
    // The last sound, decoded: the next ping is nearly always the same one.
    let mut cached: Option<(String, Pcm)> = None;
    loop {
        // Woken now and then while something plays, to tidy up behind it.
        let request = if output.busy() {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(request) => Some(request),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(request) => Some(request),
                Err(_) => return,
            }
        };
        let Some(first) = request else {
            output.poll();
            continue;
        };
        // Only the newest of a burst is worth starting.
        let request = rx.try_iter().last().unwrap_or(first);
        if cached.as_ref().is_none_or(|(id, _)| *id != request.id) {
            match load(&request.id) {
                Ok(pcm) => cached = Some((request.id.clone(), pcm)),
                Err(err) => {
                    if let Some(report) = request.on_error {
                        report(format!("{err:#}"));
                    }
                    continue;
                }
            }
        }
        if let Some((_, pcm)) = &cached {
            output.play(to_wav(pcm, request.volume), request.on_error);
        }
    }
}

#[cfg(windows)]
mod output {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};

    type Report = Option<Box<dyn FnOnce(String) + Send>>;

    /// Holds the WAV being played: `SND_ASYNC` reads it after the call has
    /// returned, so it has to outlive the sound.
    #[derive(Default)]
    pub struct Output {
        playing: Vec<u8>,
    }

    impl Output {
        pub fn busy(&self) -> bool {
            false
        }

        pub fn poll(&mut self) {}

        pub fn play(&mut self, wav: Vec<u8>, on_error: Report) {
            // Stopped before the buffer it is reading is replaced.
            // SAFETY: a null sound is the documented way to stop playback.
            unsafe { PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0) };
            self.playing = wav;
            // SAFETY: with SND_MEMORY the pointer is a whole WAV file in
            // memory, which `self.playing` keeps in place until the next
            // call has stopped it.
            let started = unsafe {
                PlaySoundW(
                    self.playing.as_ptr().cast(),
                    std::ptr::null_mut(),
                    SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
                )
            };
            if started == 0 && let Some(report) = on_error {
                report(tr!("Windows refused to play it", "Windows не смогла его воспроизвести", "Windows не змогла його відтворити", "Windows je odbio da ga pusti"));
            }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            // SAFETY: as above.
            unsafe { PlaySoundW(std::ptr::null(), std::ptr::null_mut(), 0) };
        }
    }
}

#[cfg(not(windows))]
mod output {
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    type Report = Option<Box<dyn FnOnce(String) + Send>>;

    /// The players tried, in order: PipeWire's, PulseAudio's, ALSA's.
    const PLAYERS: &[(&str, &[&str])] = &[("pw-play", &[]), ("paplay", &[]), ("aplay", &["-q"])];

    #[derive(Default)]
    pub struct Output {
        /// The player at work, and which of [`PLAYERS`] it is.
        child: Option<(Child, usize)>,
        on_error: Report,
    }

    /// The file handed to the player: in the user's own runtime folder,
    /// which nobody else can write to.
    fn wav_path() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(crate::config::config_dir)
            .join(format!("p2p-chat-ping-{}.wav", std::process::id()))
    }

    impl Output {
        pub fn busy(&self) -> bool {
            self.child.is_some()
        }

        pub fn play(&mut self, wav: Vec<u8>, on_error: Report) {
            self.stop();
            self.on_error = on_error;
            if let Err(err) = std::fs::write(wav_path(), wav) {
                self.fail(err.to_string());
                return;
            }
            self.start_from(0);
        }

        /// Starts the first player from `first` on that is installed.
        fn start_from(&mut self, first: usize) {
            for (index, (program, args)) in PLAYERS.iter().enumerate().skip(first) {
                let child = Command::new(program)
                    .args(*args)
                    .arg(wav_path())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                if let Ok(child) = child {
                    self.child = Some((child, index));
                    return;
                }
            }
            self.fail(tr!(
                "no working player was found - install pw-play, paplay or aplay",
                "не найден рабочий проигрыватель: установите pw-play, paplay или aplay",
                "не знайдено робочого програвача: встановіть pw-play, paplay або aplay",
                "nije pronađen plejer, instalirajte pw-play, paplay ili aplay"
            ));
        }

        /// Collects a player that has finished, and moves on to the next one
        /// if it gave up: pw-play may be installed with no PipeWire running.
        pub fn poll(&mut self) {
            let Some((child, index)) = &mut self.child else { return };
            let index = *index;
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) if status.success() => {
                    self.child = None;
                    self.on_error = None;
                    let _ = std::fs::remove_file(wav_path());
                }
                _ => {
                    self.child = None;
                    self.start_from(index + 1);
                }
            }
        }

        fn stop(&mut self) {
            if let Some((mut child, _)) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }

        fn fail(&mut self, why: String) {
            let _ = std::fs::remove_file(wav_path());
            if let Some(report) = self.on_error.take() {
                report(why);
            }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            self.stop();
            let _ = std::fs::remove_file(wav_path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("p2p-chat-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn the_three_built_in_sounds_decode() {
        assert_eq!(BUILTIN.len(), 3);
        assert!(BUILTIN.iter().any(|sound| sound.id == DEFAULT_ID));
        for sound in BUILTIN {
            let pcm = load(sound.id).expect(sound.id);
            assert_eq!(pcm.rate, 44_100, "{}", sound.id);
            assert!(pcm.samples.iter().any(|s| *s != 0), "{} is silent", sound.id);
        }
    }

    #[test]
    fn volume_scales_the_samples_and_the_wav_reads_back() {
        let pcm = Pcm { rate: 8000, channels: 1, samples: vec![1000, -1000, 32767, 0] };
        assert_eq!(decode(&to_wav(&pcm, 1.0), "wav").unwrap(), pcm);
        let quiet = decode(&to_wav(&pcm, 0.5), "wav").unwrap();
        assert_eq!(quiet.samples, vec![250, -250, 8191, 0]);
        let silent = decode(&to_wav(&pcm, 0.0), "wav").unwrap();
        assert!(silent.samples.iter().all(|s| *s == 0));
    }

    #[test]
    fn a_long_sound_is_cut_short() {
        let pcm = Pcm { rate: 1000, channels: 1, samples: vec![5; 60_000] };
        assert_eq!(decode(&to_wav(&pcm, 1.0), "wav").unwrap().samples.len(), 1000 * MAX_SECONDS);
    }

    #[test]
    fn added_sounds_are_copied_checked_and_never_overwritten() {
        let from = temp_dir("sound-from");
        let to = temp_dir("sound-to");
        let source = from.join("Дзынь.WAV");
        let pcm = Pcm { rate: 8000, channels: 2, samples: vec![7; 64] };
        std::fs::write(&source, to_wav(&pcm, 1.0)).unwrap();

        assert_eq!(add_to(&source, &to).unwrap(), "file:Дзынь.wav");
        assert_eq!(add_to(&source, &to).unwrap(), "file:Дзынь (2).wav");
        let added: Vec<_> = list_in(&to).into_iter().filter(|s| !s.builtin).collect();
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].name, "Дзынь");

        let fake = from.join("not-a-sound.mp3");
        std::fs::write(&fake, b"hello").unwrap();
        assert!(add_to(&fake, &to).is_err());
        assert!(add_to(&from.join("notes.txt"), &to).is_err());
        assert_eq!(list_in(&to).len(), BUILTIN.len() + 2);

        let _ = std::fs::remove_dir_all(&from);
        let _ = std::fs::remove_dir_all(&to);
    }

    /// At volume zero, so it checks the system's side without a noise.
    #[test]
    #[ignore = "needs a sound system"]
    fn the_system_plays_a_sound() {
        let player = Player::start();
        let (tx, rx) = mpsc::channel();
        player.test("builtin:amenbreak", 0.0, move |why| {
            let _ = tx.send(why);
        });
        // The sender is dropped unused once the sound has been accepted.
        match rx.recv_timeout(Duration::from_secs(5)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_id_cannot_lead_out_of_the_sounds_folder() {
        let dir = Path::new("/sounds");
        assert_eq!(user_file("file:a.wav", dir), Some(dir.join("a.wav")));
        for id in ["file:../config.toml", "file:/etc/passwd", "file:..", "file:", "file:a\\b.wav", DEFAULT_ID] {
            assert_eq!(user_file(id, dir), None, "{id}");
        }
    }
}
