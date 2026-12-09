use crate::ActivityConfig;
use serde::{Deserialize, Serialize, de::value::StrDeserializer};
use std::io;
use std::num::NonZeroU32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum ActivityTimer {
    Elapsed,
    Countdown { seconds: NonZeroU32 },
    None,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ActivityField {
    Details,
    State,
    LargeImage,
    LargeText,
    SmallImage,
    SmallText,
    Instance,
    Buttons,
    Timer,
    Timestamps,
    #[serde(rename = "timestamps.start")]
    Start,
    #[serde(rename = "timestamps.end")]
    End,
    Party,
    #[serde(rename = "party.id")]
    PartyId,
    #[serde(rename = "party.size")]
    PartySize,
    Secrets,
    #[serde(rename = "secrets.join")]
    Join,
    #[serde(rename = "secrets.spectate")]
    Spectate,
    #[serde(rename = "secrets.match")]
    Match,
}

impl ActivityField {
    pub(super) fn parse(value: &str) -> io::Result<Self> {
        Self::deserialize(StrDeserializer::<serde::de::value::Error>::new(value)).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Unknown activity field for --unset",
            )
        })
    }

    pub(super) fn clear(self, activity: &mut ActivityConfig) {
        match self {
            Self::Details => activity.details = None,
            Self::State => activity.state = None,
            Self::LargeImage => activity.large_image = None,
            Self::LargeText => activity.large_text = None,
            Self::SmallImage => activity.small_image = None,
            Self::SmallText => activity.small_text = None,
            Self::Instance => activity.instance = None,
            Self::Buttons => activity.buttons = None,
            Self::Timer => activity.timer = None,
            Self::Timestamps => activity.timestamps = Default::default(),
            Self::Start => activity.timestamps.start = None,
            Self::End => activity.timestamps.end = None,
            Self::Party => activity.party = Default::default(),
            Self::PartyId => activity.party.id = None,
            Self::PartySize => activity.party.size = None,
            Self::Secrets => activity.secrets = Default::default(),
            Self::Join => activity.secrets.join = None,
            Self::Spectate => activity.secrets.spectate = None,
            Self::Match => activity.secrets.match_id = None,
        }
    }
}
