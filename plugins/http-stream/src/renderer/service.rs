//! The three services of a UPnP MediaRenderer: their descriptions, and what
//! their actions and variables stand for here.

use std::fmt::Write as _;

use super::{
    player::{Action, Player, Refusal, State, Transport},
    volume::{Volume, VolumeControl},
    xml,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    AvTransport,
    RenderingControl,
    ConnectionManager,
}

struct Variable {
    name: &'static str,
    kind: &'static str,
    allowed: &'static [&'static str],
}

const fn string(name: &'static str) -> Variable {
    Variable {
        name,
        kind: "string",
        allowed: &[],
    }
}

const fn number(name: &'static str) -> Variable {
    Variable {
        name,
        kind: "ui4",
        allowed: &[],
    }
}

const fn typed(name: &'static str, kind: &'static str) -> Variable {
    Variable {
        name,
        kind,
        allowed: &[],
    }
}

const fn one_of(name: &'static str, allowed: &'static [&'static str]) -> Variable {
    Variable {
        name,
        kind: "string",
        allowed,
    }
}

/// An action, its arguments in and its arguments out, each with the variable
/// it is related to.
type Signature = (
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static [(&'static str, &'static str)],
);

const INSTANCE: (&str, &str) = ("InstanceID", "A_ARG_TYPE_InstanceID");
const CHANNEL: (&str, &str) = ("Channel", "A_ARG_TYPE_Channel");

const AV_TRANSPORT_VARIABLES: &[Variable] = &[
    one_of(
        "TransportState",
        &[
            "NO_MEDIA_PRESENT",
            "STOPPED",
            "TRANSITIONING",
            "PLAYING",
            "PAUSED_PLAYBACK",
        ],
    ),
    one_of("TransportStatus", &["OK", "ERROR_OCCURRED"]),
    string("PlaybackStorageMedium"),
    string("RecordStorageMedium"),
    string("PossiblePlaybackStorageMedia"),
    string("PossibleRecordStorageMedia"),
    one_of("CurrentPlayMode", &["NORMAL"]),
    one_of("TransportPlaySpeed", &["1"]),
    string("RecordMediumWriteStatus"),
    string("CurrentRecordQualityMode"),
    string("PossibleRecordQualityModes"),
    number("NumberOfTracks"),
    number("CurrentTrack"),
    string("CurrentTrackDuration"),
    string("CurrentMediaDuration"),
    string("CurrentTrackMetaData"),
    string("CurrentTrackURI"),
    string("AVTransportURI"),
    string("AVTransportURIMetaData"),
    string("NextAVTransportURI"),
    string("NextAVTransportURIMetaData"),
    string("RelativeTimePosition"),
    string("AbsoluteTimePosition"),
    typed("RelativeCounterPosition", "i4"),
    typed("AbsoluteCounterPosition", "i4"),
    string("CurrentTransportActions"),
    one_of("A_ARG_TYPE_SeekMode", &["REL_TIME", "ABS_TIME", "TRACK_NR"]),
    string("A_ARG_TYPE_SeekTarget"),
    number("A_ARG_TYPE_InstanceID"),
];

const AV_TRANSPORT_ACTIONS: &[Signature] = &[
    (
        "SetAVTransportURI",
        &[
            INSTANCE,
            ("CurrentURI", "AVTransportURI"),
            ("CurrentURIMetaData", "AVTransportURIMetaData"),
        ],
        &[],
    ),
    (
        "SetNextAVTransportURI",
        &[
            INSTANCE,
            ("NextURI", "NextAVTransportURI"),
            ("NextURIMetaData", "NextAVTransportURIMetaData"),
        ],
        &[],
    ),
    (
        "GetMediaInfo",
        &[INSTANCE],
        &[
            ("NrTracks", "NumberOfTracks"),
            ("MediaDuration", "CurrentMediaDuration"),
            ("CurrentURI", "AVTransportURI"),
            ("CurrentURIMetaData", "AVTransportURIMetaData"),
            ("NextURI", "NextAVTransportURI"),
            ("NextURIMetaData", "NextAVTransportURIMetaData"),
            ("PlayMedium", "PlaybackStorageMedium"),
            ("RecordMedium", "RecordStorageMedium"),
            ("WriteStatus", "RecordMediumWriteStatus"),
        ],
    ),
    (
        "GetTransportInfo",
        &[INSTANCE],
        &[
            ("CurrentTransportState", "TransportState"),
            ("CurrentTransportStatus", "TransportStatus"),
            ("CurrentSpeed", "TransportPlaySpeed"),
        ],
    ),
    (
        "GetPositionInfo",
        &[INSTANCE],
        &[
            ("Track", "CurrentTrack"),
            ("TrackDuration", "CurrentTrackDuration"),
            ("TrackMetaData", "CurrentTrackMetaData"),
            ("TrackURI", "CurrentTrackURI"),
            ("RelTime", "RelativeTimePosition"),
            ("AbsTime", "AbsoluteTimePosition"),
            ("RelCount", "RelativeCounterPosition"),
            ("AbsCount", "AbsoluteCounterPosition"),
        ],
    ),
    (
        "GetDeviceCapabilities",
        &[INSTANCE],
        &[
            ("PlayMedia", "PossiblePlaybackStorageMedia"),
            ("RecMedia", "PossibleRecordStorageMedia"),
            ("RecQualityModes", "PossibleRecordQualityModes"),
        ],
    ),
    (
        "GetTransportSettings",
        &[INSTANCE],
        &[
            ("PlayMode", "CurrentPlayMode"),
            ("RecQualityMode", "CurrentRecordQualityMode"),
        ],
    ),
    (
        "GetCurrentTransportActions",
        &[INSTANCE],
        &[("Actions", "CurrentTransportActions")],
    ),
    ("Stop", &[INSTANCE], &[]),
    ("Play", &[INSTANCE, ("Speed", "TransportPlaySpeed")], &[]),
    ("Pause", &[INSTANCE], &[]),
    (
        "Seek",
        &[
            INSTANCE,
            ("Unit", "A_ARG_TYPE_SeekMode"),
            ("Target", "A_ARG_TYPE_SeekTarget"),
        ],
        &[],
    ),
    ("Next", &[INSTANCE], &[]),
    ("Previous", &[INSTANCE], &[]),
];

const RENDERING_CONTROL_VARIABLES: &[Variable] = &[
    string("PresetNameList"),
    typed("Mute", "boolean"),
    typed("Volume", "ui2"),
    one_of("A_ARG_TYPE_Channel", &["Master"]),
    one_of("A_ARG_TYPE_PresetName", &["FactoryDefaults"]),
    number("A_ARG_TYPE_InstanceID"),
];

const RENDERING_CONTROL_ACTIONS: &[Signature] = &[
    (
        "ListPresets",
        &[INSTANCE],
        &[("CurrentPresetNameList", "PresetNameList")],
    ),
    (
        "SelectPreset",
        &[INSTANCE, ("PresetName", "A_ARG_TYPE_PresetName")],
        &[],
    ),
    (
        "GetVolume",
        &[INSTANCE, CHANNEL],
        &[("CurrentVolume", "Volume")],
    ),
    (
        "SetVolume",
        &[INSTANCE, CHANNEL, ("DesiredVolume", "Volume")],
        &[],
    ),
    ("GetMute", &[INSTANCE, CHANNEL], &[("CurrentMute", "Mute")]),
    (
        "SetMute",
        &[INSTANCE, CHANNEL, ("DesiredMute", "Mute")],
        &[],
    ),
];

const CONNECTION_MANAGER_VARIABLES: &[Variable] = &[
    string("SourceProtocolInfo"),
    string("SinkProtocolInfo"),
    string("CurrentConnectionIDs"),
    one_of("A_ARG_TYPE_ConnectionStatus", &["OK", "Unknown"]),
    string("A_ARG_TYPE_ConnectionManager"),
    one_of("A_ARG_TYPE_Direction", &["Input", "Output"]),
    string("A_ARG_TYPE_ProtocolInfo"),
    typed("A_ARG_TYPE_ConnectionID", "i4"),
    typed("A_ARG_TYPE_AVTransportID", "i4"),
    typed("A_ARG_TYPE_RcsID", "i4"),
];

const CONNECTION_MANAGER_ACTIONS: &[Signature] = &[
    (
        "GetProtocolInfo",
        &[],
        &[
            ("Source", "SourceProtocolInfo"),
            ("Sink", "SinkProtocolInfo"),
        ],
    ),
    (
        "GetCurrentConnectionIDs",
        &[],
        &[("ConnectionIDs", "CurrentConnectionIDs")],
    ),
    (
        "GetCurrentConnectionInfo",
        &[("ConnectionID", "A_ARG_TYPE_ConnectionID")],
        &[
            ("RcsID", "A_ARG_TYPE_RcsID"),
            ("AVTransportID", "A_ARG_TYPE_AVTransportID"),
            ("ProtocolInfo", "A_ARG_TYPE_ProtocolInfo"),
            ("PeerConnectionManager", "A_ARG_TYPE_ConnectionManager"),
            ("PeerConnectionID", "A_ARG_TYPE_ConnectionID"),
            ("Direction", "A_ARG_TYPE_Direction"),
            ("Status", "A_ARG_TYPE_ConnectionStatus"),
        ],
    ),
];

/// What can be decoded, by the types servers use for it.
pub const FORMATS: &[&str] = &[
    "audio/mpeg",
    "audio/mp3",
    "audio/aac",
    "audio/aacp",
    "audio/x-aac",
    "audio/vnd.dlna.adts",
    "audio/mp4",
    "audio/m4a",
    "audio/x-m4a",
    "audio/flac",
    "audio/x-flac",
    "audio/ogg",
    "audio/x-ogg",
    "application/ogg",
    "audio/wav",
    "audio/wave",
    "audio/x-wav",
];

fn sink_protocols() -> String {
    let types: Vec<_> = FORMATS
        .iter()
        .map(|kind| format!("http-get:*:{kind}:*"))
        .collect();
    types.join(",")
}

/// Why an action failed: a number that UPnP defines, and a word on it.
pub type Fault = (u16, &'static str);

const INVALID_ACTION: Fault = (401, "Invalid Action");
const INVALID_ARGS: Fault = (402, "Invalid Args");
const ACTION_FAILED: Fault = (501, "Action Failed");

impl From<Refusal> for Fault {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::TransitionNotAvailable => (701, "Transition not available"),
            Refusal::SeekModeNotSupported => (710, "Seek mode not supported"),
            Refusal::IllegalSeekTarget => (711, "Illegal seek target"),
        }
    }
}

type Values = Vec<(&'static str, String)>;

impl Service {
    pub const ALL: [Self; 3] = [
        Self::AvTransport,
        Self::RenderingControl,
        Self::ConnectionManager,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::AvTransport => "AVTransport",
            Self::RenderingControl => "RenderingControl",
            Self::ConnectionManager => "ConnectionManager",
        }
    }

    pub fn kind(self) -> String {
        format!("urn:schemas-upnp-org:service:{}:1", self.name())
    }

    const fn variables(self) -> &'static [Variable] {
        match self {
            Self::AvTransport => AV_TRANSPORT_VARIABLES,
            Self::RenderingControl => RENDERING_CONTROL_VARIABLES,
            Self::ConnectionManager => CONNECTION_MANAGER_VARIABLES,
        }
    }

    const fn actions(self) -> &'static [Signature] {
        match self {
            Self::AvTransport => AV_TRANSPORT_ACTIONS,
            Self::RenderingControl => RENDERING_CONTROL_ACTIONS,
            Self::ConnectionManager => CONNECTION_MANAGER_ACTIONS,
        }
    }

    /// The document that describes this service.
    pub fn description(self) -> String {
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <scpd xmlns=\"urn:schemas-upnp-org:service-1-0\">\
             <specVersion><major>1</major><minor>0</minor></specVersion><actionList>",
        );
        for (name, inputs, outputs) in self.actions() {
            let _ = write!(out, "<action><name>{name}</name><argumentList>");
            let inputs = inputs.iter().map(|argument| ("in", argument));
            let outputs = outputs.iter().map(|argument| ("out", argument));
            for (direction, (name, variable)) in inputs.chain(outputs) {
                let _ = write!(
                    out,
                    "<argument><name>{name}</name><direction>{direction}</direction>\
                     <relatedStateVariable>{variable}</relatedStateVariable></argument>"
                );
            }
            out.push_str("</argumentList></action>");
        }
        out.push_str("</actionList><serviceStateTable>");
        let mut evented: &[&str] = &[];
        if self == Self::ConnectionManager {
            evented = &[
                "SourceProtocolInfo",
                "SinkProtocolInfo",
                "CurrentConnectionIDs",
            ];
        } else {
            out.push_str(
                "<stateVariable sendEvents=\"yes\"><name>LastChange</name>\
                 <dataType>string</dataType></stateVariable>",
            );
        }
        for variable in self.variables() {
            let events = if evented.contains(&variable.name) {
                "yes"
            } else {
                "no"
            };
            let _ = write!(
                out,
                "<stateVariable sendEvents=\"{events}\"><name>{}</name><dataType>{}</dataType>",
                variable.name, variable.kind
            );
            if !variable.allowed.is_empty() {
                out.push_str("<allowedValueList>");
                for value in variable.allowed {
                    let _ = write!(out, "<allowedValue>{value}</allowedValue>");
                }
                out.push_str("</allowedValueList>");
            }
            if variable.name == "Volume" {
                out.push_str(
                    "<allowedValueRange><minimum>0</minimum><maximum>100</maximum>\
                     <step>1</step></allowedValueRange>",
                );
            }
            out.push_str("</stateVariable>");
        }
        out.push_str("</serviceStateTable></scpd>");
        out
    }

    /// Carry out `call` and return the answer's arguments.
    pub async fn call(
        self,
        call: &xml::Call,
        player: &Player,
        volume: &VolumeControl,
    ) -> Result<Values, Fault> {
        let (name, inputs, outputs) = self
            .actions()
            .iter()
            .find(|(name, ..)| *name == call.action)
            .ok_or(INVALID_ACTION)?;
        if inputs.iter().any(|(input, _)| {
            // Often forgotten, and there is only one of each.
            !matches!(*input, "Channel" | "Speed") && call.argument(input).is_none()
        }) {
            return Err(INVALID_ARGS);
        }
        if call
            .argument("InstanceID")
            .is_some_and(|id| id.trim() != "0")
        {
            return Err((718, "Invalid InstanceID"));
        }
        self.act(name, call, player, volume).await?;

        let values = match self {
            Self::AvTransport => transport_variables(&player.state.borrow()),
            Self::RenderingControl => volume_variables(*volume.state.borrow()),
            Self::ConnectionManager => connection_variables(),
        };
        let value = |variable: &str| {
            values
                .iter()
                .find(|(name, _)| *name == variable)
                .map_or_else(|| fixed(variable).to_owned(), |(_, value)| value.clone())
        };
        Ok(outputs
            .iter()
            .map(|(name, variable)| (*name, value(variable)))
            .collect())
    }

    async fn act(
        self,
        action: &str,
        call: &xml::Call,
        player: &Player,
        volume: &VolumeControl,
    ) -> Result<(), Fault> {
        let argument = |name| call.argument(name).map(str::trim).unwrap_or_default();
        let media = |uri, description| {
            let uri = argument(uri);
            if uri.is_empty() {
                Ok(None)
            } else if uri.starts_with("http://") || uri.starts_with("https://") {
                let description = call.argument(description).unwrap_or_default();
                Ok(Some(xml::media(uri.to_owned(), description.to_owned())))
            } else {
                Err((716, "Resource not found"))
            }
        };
        let action = match action {
            "SetAVTransportURI" => Action::SetMedia(media("CurrentURI", "CurrentURIMetaData")?),
            "SetNextAVTransportURI" => Action::SetNext(media("NextURI", "NextURIMetaData")?),
            "Play" => Action::Play,
            "Pause" => Action::Pause,
            "Stop" => Action::Stop,
            "Next" => Action::Next,
            // There is no list to go back in, only the beginning of the track.
            "Previous" => Action::Seek(std::time::Duration::ZERO),
            "Seek" => match argument("Unit") {
                "REL_TIME" | "ABS_TIME" => Action::Seek(
                    xml::parse_time(argument("Target")).ok_or(Refusal::IllegalSeekTarget)?,
                ),
                "TRACK_NR" if matches!(argument("Target"), "0" | "1") => {
                    Action::Seek(std::time::Duration::ZERO)
                }
                "TRACK_NR" => return Err(Refusal::IllegalSeekTarget.into()),
                _ => return Err(Refusal::SeekModeNotSupported.into()),
            },
            "SetVolume" => {
                let level = argument("DesiredVolume")
                    .parse()
                    .map_err(|_| INVALID_ARGS)?;
                if level > 100 {
                    return Err((601, "Argument Value Out of Range"));
                }
                return volume.set_level(level).await.map_err(|_| ACTION_FAILED);
            }
            "SetMute" => {
                let muted = match argument("DesiredMute").to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => true,
                    "0" | "false" | "no" => false,
                    _ => return Err(INVALID_ARGS),
                };
                return volume.set_muted(muted).await.map_err(|_| ACTION_FAILED);
            }
            // Everything else only asks.
            _ => return Ok(()),
        };
        player.act(action).await.map_err(Fault::from)
    }

    /// All evented variables, as the body of an event.
    pub fn event(self, state: &State, volume: Volume) -> String {
        match self {
            Self::AvTransport => {
                let mut values = transport_variables(state);
                // These change all the time and have to be asked for.
                values.retain(|(name, _)| !name.ends_with("TimePosition"));
                let change = xml::last_change("urn:schemas-upnp-org:metadata-1-0/AVT/", &values);
                xml::properties(&[("LastChange", change)])
            }
            Self::RenderingControl => {
                let change = xml::last_change(
                    "urn:schemas-upnp-org:metadata-1-0/RCS/",
                    &volume_variables(volume),
                );
                xml::properties(&[("LastChange", change)])
            }
            Self::ConnectionManager => xml::properties(&connection_variables()),
        }
    }
}

fn transport_variables(state: &State) -> Values {
    let media = state.media.as_ref();
    let next = state.next.as_ref();
    let uri = media.map(|media| media.uri.clone()).unwrap_or_default();
    let description = media
        .map(|media| media.description.clone())
        .unwrap_or_default();
    let tracks = String::from(if media.is_some() { "1" } else { "0" });
    let duration = xml::time(state.duration().unwrap_or_default());
    let position = xml::time(state.position());

    let transport = match state.transport {
        Transport::NoMedia => "NO_MEDIA_PRESENT",
        Transport::Stopped => "STOPPED",
        Transport::Transitioning => "TRANSITIONING",
        Transport::Playing => "PLAYING",
        Transport::Paused => "PAUSED_PLAYBACK",
    };
    let mut actions = match state.transport {
        Transport::NoMedia => vec![],
        Transport::Stopped => vec!["Play"],
        Transport::Transitioning => vec!["Stop"],
        Transport::Playing => vec!["Pause", "Stop"],
        Transport::Paused => vec!["Play", "Stop"],
    };
    if state.can_seek() {
        actions.push("Seek");
    }
    if next.is_some() {
        actions.push("Next");
    }
    vec![
        ("TransportState", transport.to_owned()),
        (
            "TransportStatus",
            String::from(if state.failed { "ERROR_OCCURRED" } else { "OK" }),
        ),
        ("CurrentPlayMode", "NORMAL".to_owned()),
        ("TransportPlaySpeed", "1".to_owned()),
        ("PlaybackStorageMedium", "NETWORK".to_owned()),
        ("NumberOfTracks", tracks.clone()),
        ("CurrentTrack", tracks),
        ("CurrentTrackDuration", duration.clone()),
        ("CurrentMediaDuration", duration),
        ("CurrentTrackMetaData", description.clone()),
        ("CurrentTrackURI", uri.clone()),
        ("AVTransportURI", uri),
        ("AVTransportURIMetaData", description),
        (
            "NextAVTransportURI",
            next.map(|media| media.uri.clone()).unwrap_or_default(),
        ),
        (
            "NextAVTransportURIMetaData",
            next.map(|media| media.description.clone())
                .unwrap_or_default(),
        ),
        ("RelativeTimePosition", position.clone()),
        ("AbsoluteTimePosition", position),
        ("CurrentTransportActions", actions.join(",")),
    ]
}

fn volume_variables(volume: Volume) -> Values {
    vec![
        ("Volume", volume.level.to_string()),
        ("Mute", u8::from(volume.muted).to_string()),
    ]
}

fn connection_variables() -> Values {
    vec![
        ("SourceProtocolInfo", String::new()),
        ("SinkProtocolInfo", sink_protocols()),
        ("CurrentConnectionIDs", "0".to_owned()),
    ]
}

/// Variables that never change and are only ever asked for.
fn fixed(variable: &str) -> &'static str {
    match variable {
        "RelativeCounterPosition" | "AbsoluteCounterPosition" => "2147483647",
        "PossiblePlaybackStorageMedia" => "NETWORK",
        "PresetNameList" => "FactoryDefaults",
        "A_ARG_TYPE_RcsID" | "A_ARG_TYPE_AVTransportID" => "0",
        "A_ARG_TYPE_ConnectionID" => "-1",
        "A_ARG_TYPE_Direction" => "Input",
        "A_ARG_TYPE_ConnectionStatus" => "OK",
        "A_ARG_TYPE_ProtocolInfo" | "A_ARG_TYPE_ConnectionManager" => "",
        _ => "NOT_IMPLEMENTED",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use roxmltree::Document;

    use super::*;

    #[test]
    fn descriptions_are_complete() {
        for service in Service::ALL {
            let text = service.description();
            let document = Document::parse(&text).unwrap();
            let texts = |tag: &str, parent: &str| -> Vec<String> {
                document
                    .descendants()
                    .filter(|node| {
                        node.tag_name().name() == tag
                            && node.parent().is_some_and(|p| p.tag_name().name() == parent)
                    })
                    .filter_map(|node| node.text().map(str::to_owned))
                    .collect()
            };
            let variables = texts("name", "stateVariable");
            for related in texts("relatedStateVariable", "argument") {
                assert!(variables.contains(&related), "{service:?}: {related}");
            }
        }
    }

    #[test]
    fn an_event_says_what_plays() {
        let state = State {
            transport: Transport::Playing,
            media: Some(xml::media(
                "http://a/b.mp3".into(),
                "<x a=\"&amp;\"/>".into(),
            )),
            ..State::default()
        };
        let event = Service::AvTransport.event(&state, Volume::default());
        let event = Document::parse(&event).unwrap();
        let change = event
            .descendants()
            .find(|node| node.has_tag_name("LastChange"))
            .and_then(|node| node.text())
            .unwrap();
        let change = Document::parse(change).unwrap();
        let value = |name: &str| {
            change
                .descendants()
                .find(|node| node.tag_name().name() == name)
                .and_then(|node| node.attribute("val"))
        };
        assert_eq!(value("TransportState"), Some("PLAYING"));
        assert_eq!(value("CurrentTrackMetaData"), Some("<x a=\"&amp;\"/>"));
        assert_eq!(value("CurrentTransportActions"), Some("Pause,Stop"));
        assert_eq!(value("RelativeTimePosition"), None);
    }

    #[test]
    fn without_a_track_there_is_no_position() {
        assert_eq!(State::default().position(), Duration::ZERO);
        let values = transport_variables(&State::default());
        assert!(values.contains(&("CurrentTrackDuration", "0:00:00".to_owned())));
        assert!(values.contains(&("TransportState", "NO_MEDIA_PRESENT".to_owned())));
    }
}
