//! The five kinds: what each accepts, its settings with their defaults and ranges, and its prompt.
//!
//! A kind is a preparation routine, which is why the five are fixed in code: adding one means
//! writing the routine, not a row in a file. What a person can change - the sizes, the rates, the
//! prompt - is a setting, kept in `settings.json` as an override on the defaults here, so a better
//! default in a later release reaches everybody who did not override it.
//!
//! The ffmpeg work itself lands in this file with the preparation step of the build.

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
        fields: &[("long_edge", 1024), ("quality", 80)],
        prompt: "Describe this image for a search index. Write three short paragraphs. 1: what is \
                 in the picture: the subject, the setting, the people by role rather than name, the \
                 objects, and the time of day if you can tell. 2: the mood and the style: the \
                 light, the colours, and whether it is a photo, a drawing, a screenshot, or a \
                 diagram. 3: every piece of text in the image, word for word, in reading order, and \
                 its language. End with one line of five to ten keywords.",
    },
    Kind {
        name: "document",
        takes: "a PDF, or a picture of a page",
        fields: &[("long_edge", 2048), ("quality", 85)],
        prompt: "Summarise this document for a search index. Say what it is (a letter, an invoice, \
                 a contract, an article, a form), who it is from and to, and what it is about. List \
                 every date, amount, reference number, and name in it. Then give a one-paragraph \
                 summary in the document's own language. End with one line of five to ten keywords.",
    },
    Kind {
        name: "speech",
        takes: "anything with an audio stream",
        fields: &[("channels", 1), ("sample_rate", 16000), ("bitrate", 32)],
        prompt: "Transcribe the speech word for word, in its own language. Start a new line when \
                 the speaker changes, and label the speakers Speaker 1, Speaker 2, and so on when \
                 you can tell them apart. Write [inaudible] for what you cannot make out, and leave \
                 filler sounds out. After the transcript, add one line with the language, the \
                 number of speakers, and the setting (a call, a lecture, a conversation) as far as \
                 you can tell.",
    },
    Kind {
        name: "music",
        takes: "anything with an audio stream",
        fields: &[("channels", 1), ("sample_rate", 24000), ("bitrate", 64)],
        prompt: "Describe this music so a person can find it again: the genre and subgenre, the \
                 tempo, the mood, the instruments, whether there are vocals and in which language, \
                 and the lyrics you can make out. Name the artist or the song only if you are sure, \
                 and say unknown otherwise. End with one line of five to ten keywords.",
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
        prompt: "You get frames taken at equal intervals, in order, and the audio track. Describe \
                 the video for a search index: what happens, in order; who appears, by role rather \
                 than name; where it is; what is said, as a transcript if it is short and as a \
                 summary if it is long; and any text on screen, word for word. End with one line of \
                 five to ten keywords.",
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
pub const MP3_RATES: &[i64] = &[
    8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000,
];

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
            Err(format!("`{field}` must be between {low} and {high}, not {value}"))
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
/// because a value passed straight through would mean the opposite. The ffmpeg commands of the
/// preparation step are its caller; until they land, only the tests read it.
#[allow(dead_code)]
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
}
