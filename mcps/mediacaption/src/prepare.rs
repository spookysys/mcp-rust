//! The five kinds: what each accepts, its settings with their defaults and ranges, and its prompt.
//!
//! A kind is a preparation routine, which is why the five are fixed in code: adding one means
//! writing the routine, not a row in a file. What a person can change - the sizes, the rates, the
//! prompt - is a setting, kept in `settings.json` as an override on the defaults here, so a better
//! default in a later release reaches everybody who did not override it.
//!
//! Everything goes through `ffmpeg` and `ffprobe`, spawned the way `mcp::secret` spawns
//! `secret-tool`: arguments as a list, never a shell, stderr in the error message. The parts are
//! written into `<dir>.new` and renamed, so a parts directory that exists is complete.

/// One kind: a name, what it accepts, the settings it has with their defaults, and its prompt.
pub struct Kind {
    pub name: &'static str,
    /// What the kind accepts, said to a caller by `list_kinds`.
    pub takes: &'static str,
    /// The settings this kind has, each with its shipped default. A field not in this list is
    /// refused by name: `frames` means nothing to `image`.
    pub fields: &'static [(&'static str, i64)],
    /// The shipped prompt, written for a search index: small text that stands in for a large file.
    pub prompt: &'static str,
}

pub const KINDS: &[Kind] = &[
    Kind {
        name: "image",
        takes: "anything ffmpeg decodes as a picture; of an animation, the first frame",
        fields: &[("long_edge", 512), ("quality", 80)],
        prompt: "Describe this image for a search index. Write three short paragraphs. 1: what \
                 is in the picture: the subject, the setting, the people by role rather than \
                 name, the objects, and the time of day if you can tell. 2: the mood and the \
                 style: the light, the colours, and whether it is a photo, a drawing, a \
                 screenshot, or a diagram. 3: every piece of text in the image, word for word, \
                 in reading order, and its language. End with one line of five to ten keywords. \
                 You are writing a record, not talking to anyone: never address a reader and \
                 never ask for another file. If you will not describe this file at all, answer \
                 with exactly `CANNOT_DESCRIBE: ` and your reason, and nothing else. If the \
                 picture is blank, one flat colour, a test pattern, too dark to make out, or \
                 otherwise not something the above fits, say so in one sentence and describe \
                 exactly what you did receive.",
    },
    Kind {
        name: "document",
        takes: "a PDF, or a picture of a page",
        fields: &[("long_edge", 1024), ("quality", 85)],
        prompt: "Summarise this document for a search index. Say what it is (a letter, an \
                 invoice, a contract, an article, a form), who it is from and to, and what it is \
                 about. List every date, amount, reference number, and name in it. Then give a \
                 one-paragraph summary in the document's own language. End with one line of five \
                 to ten keywords. You are writing a record, not talking to anyone: never address \
                 a reader and never ask for another file. If you will not describe this file at \
                 all, answer with exactly `CANNOT_DESCRIBE: ` and your reason, and nothing else. \
                 If the page is blank, unreadable, or carries no document at all, say so in one \
                 sentence and describe exactly what you did receive.",
    },
    Kind {
        name: "speech",
        takes: "anything with an audio stream",
        fields: &[("channels", 1), ("sample_rate", 16000), ("bitrate", 32)],
        prompt: "Transcribe the speech word for word, in its own language. Start a new line when \
                 the speaker changes, and label the speakers Speaker 1, Speaker 2, and so on \
                 when you can tell them apart. Write [inaudible] for what you cannot make out, \
                 and leave filler sounds out. After the transcript, add one line with the \
                 language, the number of speakers, and the setting (a call, a lecture, a \
                 conversation) as far as you can tell. You are writing a record, not talking to \
                 anyone: never address a reader and never ask for another file. If you will not \
                 describe this file at all, answer with exactly `CANNOT_DESCRIBE: ` and your \
                 reason, and nothing else. If there is no speech - silence, a tone, noise, or \
                 music alone - say so in one sentence and describe what you did hear.",
    },
    Kind {
        name: "music",
        takes: "anything with an audio stream",
        fields: &[("channels", 1), ("sample_rate", 24000), ("bitrate", 64)],
        prompt: "Describe this music so a person can find it again: the genre and subgenre, the \
                 tempo, the mood, the instruments, whether there are vocals and in which \
                 language, and the lyrics you can make out. Name the artist or the song only if \
                 you are sure, and say unknown otherwise. End with one line of five to ten \
                 keywords. You are writing a record, not talking to anyone: never address a \
                 reader and never ask for another file. If you will not describe this file at \
                 all, answer with exactly `CANNOT_DESCRIBE: ` and your reason, and nothing else. \
                 If this is not music - silence, a single tone, a test signal, noise, or speech \
                 alone - say so in one sentence and describe what you did hear.",
    },
    Kind {
        name: "video",
        takes: "anything with a video stream that is a moving picture; a cover picture attached to \
                an audio file does not count",
        fields: &[
            ("frames", 5),
            ("long_edge", 640),
            ("quality", 75),
            ("channels", 1),
            ("sample_rate", 16000),
            ("bitrate", 32),
        ],
        prompt: "You get frames taken at equal intervals, in order, and the audio track. \
                 Describe the video for a search index: what happens, in order; who appears, by \
                 role rather than name; where it is; what is said, as a transcript if it is \
                 short and as a summary if it is long; and any text on screen, word for word. \
                 End with one line of five to ten keywords. You are writing a record, not \
                 talking to anyone: never address a reader and never ask for another file. If \
                 you will not describe this file at all, answer with exactly `CANNOT_DESCRIBE: ` \
                 and your reason, and nothing else. If the frames are blank, a test pattern, or \
                 otherwise carry no scene, and if the audio is silence or a tone, say so in one \
                 sentence and describe exactly what you did receive.",
    },
];

/// The kind a request named, or an error naming the five.
pub fn find(name: &str) -> Result<&'static Kind, String> {
    KINDS.iter().find(|kind| kind.name == name).ok_or_else(|| {
        let names: Vec<&str> = KINDS.iter().map(|kind| kind.name).collect();
        format!("`{name}` is not a kind; the kinds are {}", names.join(", "))
    })
}

/// The sample rates MP3 has. An enum, not a range, because the encoder refuses anything else.
pub const MP3_RATES: &[i64] = &[8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];

/// MP3's bitrate table for 24000 Hz and below (MPEG-2 and 2.5), in kbit/s.
pub const LOW_BITRATES: &[i64] = &[8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// MP3's bitrate table above 24000 Hz (MPEG-1), in kbit/s.
pub const HIGH_BITRATES: &[i64] = &[
    32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
];

/// The bitrates the encoder accepts at `sample_rate`.
pub fn bitrates(sample_rate: i64) -> &'static [i64] {
    if sample_rate <= 24000 {
        LOW_BITRATES
    } else {
        HIGH_BITRATES
    }
}

/// Check one setting's value against its range, with the other settings as they will be, because
/// the bitrate table depends on the sample rate. The error names what the field accepts.
pub fn check(field: &str, value: i64, sample_rate: i64) -> Result<(), String> {
    let range = |low: i64, high: i64| {
        if (low..=high).contains(&value) {
            Ok(())
        } else {
            Err(format!(
                "`{field}` must be between {low} and {high}, not {value}"
            ))
        }
    };
    match field {
        "long_edge" => range(64, 8000),
        "quality" => range(1, 100),
        "channels" => range(1, 2),
        "frames" => range(1, 20),
        "sample_rate" => {
            if MP3_RATES.contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "`sample_rate` must be one MP3 has: {MP3_RATES:?}, not {value}"
                ))
            }
        }
        "bitrate" => {
            let table = bitrates(sample_rate);
            if table.contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "`bitrate` at {sample_rate} Hz must be one of {table:?}, not {value}"
                ))
            }
        }
        _ => Err(format!("`{field}` is not a setting")),
    }
}

/// A person's 1-to-100 quality mapped to mjpeg's `-q:v`, where 2 is best and 31 worst. Stated
/// because a value passed straight through would mean the opposite.
pub fn jpeg_q(quality: i64) -> i64 {
    2 + ((100 - quality) * 29 + 49) / 99
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ends of the person's scale land on the ends of mjpeg's, reversed.
    #[test]
    fn quality_maps_to_mjpeg_reversed() {
        assert_eq!(jpeg_q(100), 2);
        assert_eq!(jpeg_q(1), 31);
        assert_eq!(jpeg_q(80), 8);
    }

    /// The bitrate table switches with the sample rate, which is why `check` needs both.
    #[test]
    fn the_bitrate_table_follows_the_sample_rate() {
        assert!(check("bitrate", 8, 16000).is_ok());
        assert!(check("bitrate", 8, 44100).is_err());
        assert!(check("bitrate", 320, 44100).is_ok());
        assert!(check("bitrate", 320, 16000).is_err());
    }

    // ---- test 9: preparation, against media that ffmpeg itself generates -------------------------

    /// A scratch directory of this test's own, removed when it drops.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!(
                "mcp-mediacaption-prepare-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("a scratch dir");
            Scratch(dir)
        }

        fn path(&self, name: &str) -> std::path::PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Generate a piece of media with ffmpeg. The tests need ffmpeg anyway, and a failure here
    /// names the package.
    fn media(scratch: &Scratch, name: &str, args: &[&str]) -> std::path::PathBuf {
        let out = scratch.path(name);
        let mut all = vec!["-nostdin", "-hide_banner", "-loglevel", "error", "-y"];
        all.extend_from_slice(args);
        all.push(out.to_str().expect("UTF-8"));
        let ran = std::process::Command::new("ffmpeg")
            .args(&all)
            .output()
            .expect("ffmpeg runs; install the ffmpeg package");
        assert!(
            ran.status.success(),
            "ffmpeg could not make {name}: {}",
            String::from_utf8_lossy(&ran.stderr)
        );
        out
    }

    fn kind_named(name: &str) -> &'static Kind {
        find(name).expect("a kind")
    }

    /// A two-second clip with sound gives the five frames, inside the clip, and the audio track.
    #[test]
    fn a_clip_with_sound_yields_frames_and_audio() {
        let scratch = Scratch::new("clip");
        let clip = media(
            &scratch,
            "clip.mkv",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=2:s=320x240",
                "-f",
                "lavfi",
                "-i",
                "sine=d=2",
                "-c:v",
                "mpeg4",
                "-c:a",
                "libmp3lame",
                "-shortest",
            ],
        );
        let kind = kind_named("video");
        let dir = scratch.path("parts");
        let parts = prepare(kind, &clip, kind.fields, &dir).expect("prepared");
        let names: Vec<&str> = parts.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "frame-1.jpg",
                "frame-2.jpg",
                "frame-3.jpg",
                "frame-4.jpg",
                "frame-5.jpg",
                "audio.mp3"
            ]
        );
        for part in &parts[..5] {
            assert!(part.width.expect("a width") <= 640, "{part:?}");
            assert!(dir.join(&part.name).is_file(), "{part:?} is on disk");
            let label = part.label.as_deref().expect("a label");
            assert!(label.starts_with("Frame "), "{label}");
        }
        assert!(
            parts[4].label.as_deref().expect("a label").contains("0:02"),
            "the last frame sits at 1.8 s, inside the clip: {:?}",
            parts[4].label
        );
        assert!(
            !dir.with_extension("new").exists(),
            "the .new was renamed away"
        );
    }

    /// A clip shorter than a second is one frame, because five would land on the same picture.
    #[test]
    fn a_sub_second_clip_is_one_frame() {
        let scratch = Scratch::new("short");
        let clip = media(
            &scratch,
            "short.mkv",
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc=d=0.2:s=320x240",
                "-c:v",
                "mpeg4",
            ],
        );
        let kind = kind_named("video");
        let parts = prepare(kind, &clip, kind.fields, &scratch.path("parts")).expect("prepared");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].name, "frame-1.jpg");
    }

    /// A cover picture attached to an audio file is not a moving picture.
    #[test]
    fn an_mp3_with_a_cover_is_not_a_video() {
        let scratch = Scratch::new("cover");
        let sound = media(&scratch, "sound.mp3", &["-f", "lavfi", "-i", "sine=d=2"]);
        let cover = media(
            &scratch,
            "cover.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64",
                "-frames:v",
                "1",
            ],
        );
        let tagged = scratch.path("tagged.mp3");
        let ran = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                sound.to_str().expect("UTF-8"),
                "-i",
                cover.to_str().expect("UTF-8"),
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "copy",
                "-c:v",
                "png",
                "-disposition:v:0",
                "attached_pic",
                "-id3v2_version",
                "3",
                tagged.to_str().expect("UTF-8"),
            ])
            .output()
            .expect("ffmpeg runs");
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );

        let kind = kind_named("video");
        let fault = prepare(kind, &tagged, kind.fields, &scratch.path("parts"))
            .expect_err("a cover is not a video");
        match fault {
            Fault::Rejected(said) => assert!(said.contains("moving"), "{said}"),
            Fault::Blocked(said) => panic!("wrong class: {said}"),
        }
        // The same file under `music` is fine: the audio is real.
        let music = kind_named("music");
        let parts = prepare(music, &tagged, music.fields, &scratch.path("music")).expect("audio");
        assert_eq!(parts[0].name, "audio.mp3");
    }

    /// A picture under `document` becomes a page, scaled to the document's larger edge.
    #[test]
    fn a_picture_under_document_scales_to_a_page() {
        let scratch = Scratch::new("page");
        let picture = media(
            &scratch,
            "big.png",
            &[
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=2560x1440",
                "-frames:v",
                "1",
            ],
        );
        let kind = kind_named("document");
        let parts = prepare(kind, &picture, kind.fields, &scratch.path("parts")).expect("a page");
        assert_eq!(parts[0].name, "page.jpg");
        assert_eq!(parts[0].width, Some(1024), "{:?}", parts[0]);
        assert_eq!(parts[0].height, Some(576), "{:?}", parts[0]);
    }

    /// A file ffmpeg cannot decode is rejected, and the failed attempt leaves no directory.
    #[test]
    fn a_text_file_under_image_is_rejected() {
        let scratch = Scratch::new("text");
        let text = scratch.path("notes.txt");
        std::fs::write(&text, "not a picture").expect("written");
        let kind = kind_named("image");
        let dir = scratch.path("parts");
        let fault = prepare(kind, &text, kind.fields, &dir).expect_err("text is not a picture");
        assert!(matches!(fault, Fault::Rejected(_)), "{fault:?}");
        assert!(!dir.exists() && !dir.with_extension("new").exists());
    }
}

// ---- the preparation itself ------------------------------------------------------------------------

/// The parts of one item must fit this many bytes together, which is 19 MB after base64, under
/// Gemini's 20 MB per inline request. The audio bitrate is lowered to fit; see [`fitted_bitrate`].
pub const SIZE_CAP: u64 = 14 * 1000 * 1000;

/// Why preparation did not happen. `Rejected` is this file with these settings; `Blocked` is
/// something a person must fix, such as ffmpeg not being installed.
#[derive(Debug)]
pub enum Fault {
    Rejected(String),
    Blocked(String),
}

/// One prepared part: what the model will be given, and what `inspect` reports about it.
#[derive(Debug)]
pub struct Part {
    /// The file name inside the parts directory: `image.jpg`, `frame-3.jpg`, `audio.mp3`, ...
    pub name: String,
    pub bytes: u64,
    /// What the wire calls this part.
    pub mime: &'static str,
    /// What the model is told this part is, such as `Frame 1 of 5 at 0:12`. `None` for a lone
    /// part that needs no introduction.
    pub label: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<f64>,
    pub sample_rate: Option<i64>,
    pub channels: Option<i64>,
    pub bitrate: Option<i64>,
}

impl Part {
    /// The entry the row records and `inspect` shows for this part. The mime and the label are
    /// in it because a later request is rebuilt from this record alone.
    pub fn describe(&self) -> serde_json::Value {
        let mut out = mcp::json!({ "name": self.name, "bytes": self.bytes, "mime": self.mime });
        if let Some(label) = &self.label {
            out["label"] = mcp::json!(label);
        }
        for (key, value) in [("width", self.width), ("height", self.height)] {
            if let Some(value) = value {
                out[key] = mcp::json!(value);
            }
        }
        if let Some(duration) = self.duration {
            out["duration"] = mcp::json!((duration * 10.0).round() / 10.0);
        }
        for (key, value) in [
            ("sample_rate", self.sample_rate),
            ("channels", self.channels),
            ("bitrate", self.bitrate),
        ] {
            if let Some(value) = value {
                out[key] = mcp::json!(value);
            }
        }
        out
    }
}

/// `ffprobe` ships inside the `ffmpeg` package rather than one of its own, so a missing-binary
/// message names that instead of itself. Every other binary here names its own package.
fn package_for(binary: &str) -> &str {
    match binary {
        "ffprobe" => "ffmpeg",
        other => other,
    }
}

/// Run one command, with stderr in the error. A binary that is not there is `Blocked` naming the
/// package, because no retry can install it.
fn run(binary: &str, args: &[&str]) -> Result<Vec<u8>, Fault> {
    let out = std::process::Command::new(binary)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Fault::Blocked(format!(
                    "`{binary}` is not installed; install the {} package",
                    package_for(binary)
                ))
            } else {
                Fault::Blocked(format!("cannot run {binary}: {e}"))
            }
        })?;
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(Fault::Rejected(format!(
            "{binary}: {}",
            said.trim()
                .lines()
                .last()
                .unwrap_or("failed with no message")
        )));
    }
    Ok(out.stdout)
}

/// The flags every ffmpeg call carries: no stdin to stall on, no banner, errors only, overwrite.
const FFMPEG: &[&str] = &["-nostdin", "-hide_banner", "-loglevel", "error", "-y"];

fn ffmpeg(args: &[&str]) -> Result<(), Fault> {
    let mut all: Vec<&str> = FFMPEG.to_vec();
    all.extend_from_slice(args);
    mcp::journal::trace!("ffmpeg {}", all.join(" "));
    run("ffmpeg", &all).map(|_| ())
}

/// What ffprobe says about a file: the streams and the duration.
struct Probed {
    /// A video stream that is a moving picture; a cover picture (`attached_pic`) does not count.
    video: bool,
    /// Any picture at all, cover included, decodable as a frame.
    picture: bool,
    audio: bool,
    duration: Option<f64>,
}

fn probe(path: &std::path::Path) -> Result<Probed, Fault> {
    let text = path
        .to_str()
        .ok_or_else(|| Fault::Rejected(format!("`{}` is not a UTF-8 path", path.display())))?;
    let out = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            text,
        ],
    )?;
    let parsed: serde_json::Value = serde_json::from_slice(&out).map_err(|e| {
        Fault::Rejected(format!("ffprobe answered something that is not JSON: {e}"))
    })?;
    let mut probed = Probed {
        video: false,
        picture: false,
        audio: false,
        duration: parsed["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse().ok()),
    };
    for stream in parsed["streams"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match stream["codec_type"].as_str() {
            Some("video") => {
                probed.picture = true;
                if stream["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0 {
                    probed.video = true;
                }
                if probed.duration.is_none() {
                    probed.duration = stream["duration"].as_str().and_then(|d| d.parse().ok());
                }
            }
            Some("audio") => {
                probed.audio = true;
                if probed.duration.is_none() {
                    probed.duration = stream["duration"].as_str().and_then(|d| d.parse().ok());
                }
            }
            _ => {}
        }
    }
    Ok(probed)
}

/// The width and height of a written picture, for the part's record.
fn picture_size(path: &std::path::Path) -> (Option<i64>, Option<i64>) {
    let Some(text) = path.to_str() else {
        return (None, None);
    };
    let Ok(out) = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-print_format",
            "json",
            text,
        ],
    ) else {
        return (None, None);
    };
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
    let stream = &parsed["streams"][0];
    (stream["width"].as_i64(), stream["height"].as_i64())
}

/// The largest bitrate the table allows that still fits the budget, or `None` when even the floor
/// does not fit. The floor is 16 kbit/s where the kind's default says speech, 32 where music.
fn fitted_bitrate(
    wanted: i64,
    sample_rate: i64,
    floor: i64,
    budget: u64,
    duration: f64,
) -> Option<i64> {
    let ceiling = (budget as f64 * 8.0 / duration.max(0.1) / 1000.0) as i64;
    let fitted = bitrates(sample_rate)
        .iter()
        .rev()
        .find(|&&rate| rate <= wanted.min(ceiling).max(0))
        .copied()?;
    (fitted >= floor).then_some(fitted)
}

/// A settings lookup for the values `prepare` was handed.
fn setting(values: &[(&str, i64)], name: &str) -> i64 {
    values
        .iter()
        .find(|(field, _)| *field == name)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("`{name}` missing from the settings handed in"))
}

/// The scale filter: fit the longest edge under `long_edge`, and never upscale. The `min` against
/// the input size is what stops a small picture from being blown up to the box.
fn scaled(long_edge: i64) -> String {
    format!(
        "scale=min(iw\\,{long_edge}):min(ih\\,{long_edge}):force_original_aspect_ratio=decrease"
    )
}

/// `mm:ss` for a frame's instant, the way its label says it.
fn clock(seconds: f64) -> String {
    let whole = seconds.round() as i64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// Prepare one file into `dir`: run the kind's routine into `<dir>.new`, then rename, so a parts
/// directory that exists is complete. `values` is the kind's settings in force.
pub fn prepare(
    kind: &'static Kind,
    path: &std::path::Path,
    values: &[(&str, i64)],
    dir: &std::path::Path,
) -> Result<Vec<Part>, Fault> {
    let fresh = dir.with_extension("new");
    // A `.new` left by a crash is an incomplete attempt; preparation starts over.
    let _ = std::fs::remove_dir_all(&fresh);
    std::fs::create_dir_all(&fresh)
        .map_err(|e| Fault::Blocked(format!("cannot make {}: {e}", fresh.display())))?;

    let made = build(kind, path, values, &fresh);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&fresh);
    }
    let parts = made?;

    let total: u64 = parts.iter().map(|part| part.bytes).sum();
    if total > SIZE_CAP {
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(Fault::Rejected(format!(
            "the parts come to {total} bytes together, over the {SIZE_CAP} cap"
        )));
    }

    let _ = std::fs::remove_dir_all(dir);
    std::fs::rename(&fresh, dir)
        .map_err(|e| Fault::Blocked(format!("cannot move the parts into place: {e}")))?;
    Ok(parts)
}

/// The kind's routine, writing into `into`. Only [`prepare`] calls this; the rename is its job.
fn build(
    kind: &'static Kind,
    path: &std::path::Path,
    values: &[(&str, i64)],
    into: &std::path::Path,
) -> Result<Vec<Part>, Fault> {
    let text = path
        .to_str()
        .ok_or_else(|| Fault::Rejected(format!("`{}` is not a UTF-8 path", path.display())))?;
    let probed = probe(path)?;

    match kind.name {
        "image" => {
            if !probed.picture {
                return Err(Fault::Rejected("no picture in this file".to_owned()));
            }
            let out = into.join("image.jpg");
            let label = ocr_label(text, into)?;
            picture(
                text,
                &out,
                setting(values, "long_edge"),
                setting(values, "quality"),
            )?;
            Ok(vec![part_of_picture(&out, "image.jpg", label)])
        }
        "document" => {
            // A PDF goes unchanged: the model reads its text, and re-rendering pages would only
            // lose it. Anything else must decode as a picture of a page.
            let mut head = [0u8; 5];
            let is_pdf = std::fs::File::open(path)
                .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut head))
                .is_ok()
                && &head == b"%PDF-";
            if is_pdf {
                let out = into.join("document.pdf");
                std::fs::copy(path, &out)
                    .map_err(|e| Fault::Blocked(format!("cannot copy the PDF: {e}")))?;
                let bytes = out.metadata().map(|m| m.len()).unwrap_or(0);
                if bytes > SIZE_CAP {
                    return Err(Fault::Rejected(format!(
                        "the PDF is {bytes} bytes, over the {SIZE_CAP} cap"
                    )));
                }
                return Ok(vec![Part {
                    name: "document.pdf".to_owned(),
                    bytes,
                    mime: "application/pdf",
                    label: None,
                    width: None,
                    height: None,
                    duration: None,
                    sample_rate: None,
                    channels: None,
                    bitrate: None,
                }]);
            }
            if !probed.picture {
                return Err(Fault::Rejected(
                    "not a PDF and not a picture; a document is one of the two".to_owned(),
                ));
            }
            let out = into.join("page.jpg");
            let label = ocr_label(text, into)?;
            picture(
                text,
                &out,
                setting(values, "long_edge"),
                setting(values, "quality"),
            )?;
            Ok(vec![part_of_picture(&out, "page.jpg", label)])
        }
        "speech" | "music" => {
            if !probed.audio {
                return Err(Fault::Rejected("no audio stream in this file".to_owned()));
            }
            let duration = probed.duration.ok_or_else(|| {
                Fault::Rejected("this file does not say how long it is".to_owned())
            })?;
            let floor = if kind.name == "music" { 32 } else { 16 };
            let audio = encode_audio(text, into, values, floor, SIZE_CAP, duration)?;
            Ok(vec![audio])
        }
        "video" => {
            if !probed.video {
                return Err(Fault::Rejected(
                    "no moving picture in this file, only a cover".to_owned(),
                ));
            }
            let duration = duration_or_counted(text, probed.duration)?;
            // A clip shorter than a second is one frame; nothing is taken at the very end, where
            // a seek writes nothing.
            let frames = if duration < 1.0 {
                1
            } else {
                setting(values, "frames")
            };
            let long_edge = setting(values, "long_edge");
            let quality = setting(values, "quality");
            let mut parts = Vec::new();
            for i in 0..frames {
                let at = (i as f64 + 0.5) / frames as f64 * duration;
                let name = format!("frame-{}.jpg", i + 1);
                let out = into.join(&name);
                ffmpeg(&[
                    "-ss",
                    &format!("{at:.3}"),
                    "-i",
                    text,
                    "-frames:v",
                    "1",
                    "-vf",
                    &scaled(long_edge),
                    "-q:v",
                    &jpeg_q(quality).to_string(),
                    out.to_str().expect("made from UTF-8"),
                ])?;
                parts.push(part_of_picture(
                    &out,
                    &name,
                    Some(format!("Frame {} of {frames} at {}", i + 1, clock(at))),
                ));
            }
            if probed.audio {
                let frames_bytes: u64 = parts.iter().map(|part| part.bytes).sum();
                let budget = SIZE_CAP.saturating_sub(frames_bytes);
                let mut audio = encode_audio(text, into, values, 16, budget, duration)?;
                audio.label = Some("The audio track".to_owned());
                parts.push(audio);
            }
            Ok(parts)
        }
        _ => unreachable!("the five kinds are fixed"),
    }
}

/// The original's text, read from an unscaled first frame before `picture` scales one down and
/// small print blurs away. ffmpeg takes the same first frame `picture` will use, but without its
/// `-vf scale`, into a scratch file next to the parts: an animated GIF, for one, is a format
/// tesseract refuses outright, and only `-frames:v 1` narrows an animation to one picture at all.
/// `None` when the page carries nothing tesseract can read; a missing `tesseract` blocks the item,
/// the same as a missing ffmpeg.
fn ocr_label(from: &str, into: &std::path::Path) -> Result<Option<String>, Fault> {
    let frame = into.join("ocr.jpg");
    let path = frame.to_str().expect("made from UTF-8");
    ffmpeg(&["-i", from, "-frames:v", "1", path])?;
    let out = run("tesseract", &[path, "stdout"]);
    let _ = std::fs::remove_file(&frame);
    let text = String::from_utf8_lossy(&out?).trim().to_owned();
    Ok((!text.is_empty()).then(|| format!("Text found on the original, before scaling:\n{text}")))
}

/// Scale and encode one picture, first frame only, so an animation gives its first frame instead
/// of an error.
fn picture(from: &str, to: &std::path::Path, long_edge: i64, quality: i64) -> Result<(), Fault> {
    ffmpeg(&[
        "-i",
        from,
        "-frames:v",
        "1",
        "-vf",
        &scaled(long_edge),
        "-q:v",
        &jpeg_q(quality).to_string(),
        to.to_str().expect("made from UTF-8"),
    ])
}

fn part_of_picture(path: &std::path::Path, name: &str, label: Option<String>) -> Part {
    let (width, height) = picture_size(path);
    Part {
        name: name.to_owned(),
        bytes: path.metadata().map(|m| m.len()).unwrap_or(0),
        mime: "image/jpeg",
        label,
        width,
        height,
        duration: None,
        sample_rate: None,
        channels: None,
        bitrate: None,
    }
}

/// Encode the audio track as `audio.mp3`, lowering the bitrate to fit `budget` down to `floor`.
fn encode_audio(
    from: &str,
    into: &std::path::Path,
    values: &[(&str, i64)],
    floor: i64,
    budget: u64,
    duration: f64,
) -> Result<Part, Fault> {
    let channels = setting(values, "channels");
    let sample_rate = setting(values, "sample_rate");
    let wanted = setting(values, "bitrate");
    let bitrate =
        fitted_bitrate(wanted, sample_rate, floor, budget, duration).ok_or_else(|| {
            Fault::Rejected(format!(
                "{:.0} s of audio does not fit the {budget} byte budget even at {floor} kbit/s; \
             this recording is too long",
                duration
            ))
        })?;
    let out = into.join("audio.mp3");
    ffmpeg(&[
        "-i",
        from,
        "-vn",
        "-ac",
        &channels.to_string(),
        "-ar",
        &sample_rate.to_string(),
        "-b:a",
        &format!("{bitrate}k"),
        "-codec:a",
        "libmp3lame",
        out.to_str().expect("made from UTF-8"),
    ])?;
    Ok(Part {
        name: "audio.mp3".to_owned(),
        bytes: out.metadata().map(|m| m.len()).unwrap_or(0),
        mime: "audio/mpeg",
        label: None,
        width: None,
        height: None,
        duration: Some(duration),
        sample_rate: Some(sample_rate),
        channels: Some(channels),
        bitrate: Some(bitrate),
    })
}

/// The duration, counted the slow way when the container does not say: a stream written by a live
/// source reports none, and the frames are then counted once.
fn duration_or_counted(text: &str, said: Option<f64>) -> Result<f64, Fault> {
    if let Some(duration) = said {
        return Ok(duration);
    }
    let out = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-count_frames",
            "-show_entries",
            "stream=nb_read_frames,avg_frame_rate",
            "-print_format",
            "json",
            text,
        ],
    )?;
    let parsed: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
    let stream = &parsed["streams"][0];
    let frames: f64 = stream["nb_read_frames"]
        .as_str()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0.0);
    let rate = stream["avg_frame_rate"]
        .as_str()
        .and_then(|r| r.split_once('/'))
        .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
        .filter(|r| r.is_finite() && *r > 0.0);
    match rate {
        Some(rate) if frames > 0.0 => Ok(frames / rate),
        _ => Err(Fault::Rejected(
            "this file does not say how long it is, and its frames cannot be counted".to_owned(),
        )),
    }
}
