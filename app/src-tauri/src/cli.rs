//! Command-line flags. A normal start needs none.

use std::path::PathBuf;

use wikihelp_core::{SpeechEngine, VoiceSettings};

pub const USAGE: &str = "\
usage: wikihelp [--data-dir <folder>] [--tts <openai|piper|off>] [--demo] [--ask <question>]
                [--any-window]

  --data-dir <folder>  wiki.db, models/ and stage.json are in this folder
                       (development: --data-dir data, from the workspace root)
  --tts <engine>       spoken replies for this run, whatever settings.json says:
                         openai  OpenAI only (OPENAI_API_KEY; no Piper fallback)
                         piper   Piper, the local voice (downloaded on first use, about 85 MB)
                         off     no spoken replies
  --demo               play one canned question on the overlay; no microphone, Whisper or Claude
  --ask <question>     ask a typed question once the overlay is up, as if it had been heard
  --any-window         take the talk key in every window, not only the game (debug builds)";

/// `--tts`: spoken replies for this run, overriding the settings file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tts {
    /// On, OpenAI only (no Piper fallback).
    OpenAi,
    /// On, Piper.
    Piper,
    /// Off.
    Off,
}

impl Tts {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "piper" => Ok(Self::Piper),
            "off" => Ok(Self::Off),
            _ => Err(format!(
                "unknown --tts value {value:?} (openai, piper or off)"
            )),
        }
    }

    /// The value as written on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Piper => "piper",
            Self::Off => "off",
        }
    }

    /// Overrides the voice settings loaded from the file. Voice names are kept.
    pub fn apply(self, voice: &mut VoiceSettings) {
        match self {
            Self::OpenAi => {
                voice.enabled = true;
                voice.engine = SpeechEngine::OpenAi;
                voice.fallback_to_piper = false;
            }
            Self::Piper => {
                voice.enabled = true;
                voice.engine = SpeechEngine::Piper;
            }
            Self::Off => voice.enabled = false,
        }
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub data_dir: Option<PathBuf>,
    pub tts: Option<Tts>,
    pub demo: bool,
    pub ask: Option<String>,
    pub any_window: bool,
}

/// Parses the arguments after the program name. `--flag value` and `--flag=value` both work.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let switch = |on: &mut bool| match inline {
            None => {
                *on = true;
                Ok(())
            }
            Some(_) => Err(format!("{flag} takes no value")),
        };
        match flag {
            "--demo" => switch(&mut out.demo)?,
            "--any-window" => switch(&mut out.any_window)?,
            "--data-dir" | "--ask" | "--tts" => {
                let value = inline
                    .or_else(|| args.next())
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| format!("{flag} needs a value"))?;
                match flag {
                    "--data-dir" => out.data_dir = Some(value.into()),
                    "--ask" => out.ask = Some(value),
                    _ => out.tts = Some(Tts::parse(&value)?),
                }
            }
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown argument {arg:?}")),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Args, String> {
        parse(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn no_flags_is_a_normal_start() {
        assert_eq!(parse_str(&[]), Ok(Args::default()));
    }

    #[test]
    fn flags_and_values() {
        assert_eq!(
            parse_str(&["--data-dir", "data", "--any-window"]),
            Ok(Args {
                data_dir: Some("data".into()),
                any_window: true,
                ..Args::default()
            })
        );
        assert_eq!(
            parse_str(&[
                "--data-dir=C:/x y/data",
                "--ask",
                "where is the dungeon",
                "--demo"
            ]),
            Ok(Args {
                data_dir: Some("C:/x y/data".into()),
                ask: Some("where is the dungeon".into()),
                demo: true,
                ..Args::default()
            })
        );
        assert_eq!(
            parse_str(&["--ask=what is 1=1"]).unwrap().ask.as_deref(),
            Some("what is 1=1")
        );
    }

    #[test]
    fn mistakes_are_reported() {
        assert_eq!(
            parse_str(&["--data-dir"]),
            Err("--data-dir needs a value".into())
        );
        assert_eq!(
            parse_str(&["--data-dir="]),
            Err("--data-dir needs a value".into())
        );
        assert_eq!(
            parse_str(&["--data_dir", "data"]),
            Err("unknown argument \"--data_dir\"".into())
        );
        assert_eq!(
            parse_str(&["--demo=yes"]),
            Err("--demo takes no value".into())
        );
        assert_eq!(parse_str(&["--help"]), Err(String::new()));
    }

    #[test]
    fn tts_values() {
        for (args, tts) in [
            (&["--tts", "openai"][..], Tts::OpenAi),
            (&["--tts=piper"][..], Tts::Piper),
            (&["--tts", "off"][..], Tts::Off),
            (&["--tts", "OpenAI"][..], Tts::OpenAi),
        ] {
            assert_eq!(parse_str(args).unwrap().tts, Some(tts), "{args:?}");
        }
        assert_eq!(
            parse_str(&[]).unwrap().tts,
            None,
            "no flag: settings decide"
        );
        assert_eq!(
            parse_str(&["--tts", "loud"]),
            Err("unknown --tts value \"loud\" (openai, piper or off)".into())
        );
        assert_eq!(parse_str(&["--tts"]), Err("--tts needs a value".into()));
        assert_eq!(parse_str(&["--tts="]), Err("--tts needs a value".into()));
        assert_eq!(
            parse_str(&["--data-dir", "data", "--tts", "piper"]),
            Ok(Args {
                data_dir: Some("data".into()),
                tts: Some(Tts::Piper),
                ..Args::default()
            })
        );
    }

    #[test]
    fn tts_overrides_the_voice_settings() {
        // From a file with replies off, OpenAI with the Piper fallback, and own voice names.
        let file = VoiceSettings {
            enabled: false,
            engine: SpeechEngine::OpenAi,
            voice: "marin".into(),
            piper_voice: Some("en_GB-alan-medium".into()),
            fallback_to_piper: true,
        };

        let mut v = file.clone();
        Tts::OpenAi.apply(&mut v);
        assert!(v.enabled);
        assert_eq!(v.engine, SpeechEngine::OpenAi);
        assert!(!v.fallback_to_piper, "OpenAI only");
        assert_eq!(v.voice, "marin");

        let mut v = file.clone();
        Tts::Piper.apply(&mut v);
        assert!(v.enabled);
        assert_eq!(v.engine, SpeechEngine::Piper);
        assert_eq!(v.piper_voice.as_deref(), Some("en_GB-alan-medium"));

        // Off, whatever the file says.
        let mut v = VoiceSettings {
            enabled: true,
            engine: SpeechEngine::Piper,
            ..file.clone()
        };
        Tts::Off.apply(&mut v);
        assert!(!v.enabled);
        assert_eq!(
            VoiceSettings { enabled: true, ..v },
            VoiceSettings {
                enabled: true,
                engine: SpeechEngine::Piper,
                ..file
            },
            "nothing else changes"
        );
        assert_eq!(
            [Tts::OpenAi, Tts::Piper, Tts::Off].map(Tts::name),
            ["openai", "piper", "off"]
        );
    }
}
