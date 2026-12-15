use crate::wire::prelude::*;
use crate::wire::utf16_text::Utf16TextPublic;

use super::SessionStructuredErrorDto;

#[derive(Debug, Clone, PartialEq)]
pub enum SessionMessageCompactionDto {
    Running(SessionMessageCompactionRunningDto),
    Completed(SessionMessageCompactionCompletedDto),
    Failed(SessionMessageCompactionFailedDto),
}

impl serde::Serialize for SessionMessageCompactionDto {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Running(value) => serde::Serialize::serialize(value, serializer),
            Self::Completed(value) => serde::Serialize::serialize(value, serializer),
            Self::Failed(value) => serde::Serialize::serialize(value, serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for SessionMessageCompactionDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct CompactionVisitor;

        impl<'de> serde::de::Visitor<'de> for CompactionVisitor {
            type Value = SessionMessageCompactionDto;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("tag-first compaction union")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let Some(first) = serde::de::MapAccess::next_key::<BoundedString<256>>(&mut map)?
                else {
                    return Err(<A::Error as serde::de::Error>::missing_field("type"));
                };
                if first.as_str() != "type" {
                    return Err(<A::Error as serde::de::Error>::unknown_field(
                        first.as_str(),
                        &["type"],
                    ));
                }
                let kind: DtoString = serde::de::MapAccess::next_value(&mut map)?;
                if kind.as_str() != "compaction" {
                    return Err(<A::Error as serde::de::Error>::unknown_variant(
                        kind.as_str(),
                        &["compaction"],
                    ));
                }

                let Some(second) = serde::de::MapAccess::next_key::<BoundedString<256>>(&mut map)?
                else {
                    return Err(<A::Error as serde::de::Error>::missing_field("status"));
                };
                if second.as_str() != "status" {
                    return Err(<A::Error as serde::de::Error>::unknown_field(
                        second.as_str(),
                        &["status"],
                    ));
                }
                let status: DtoString = serde::de::MapAccess::next_value(&mut map)?;
                let replay = crate::wire::dto::ReplayMap::new(
                    ["type", "status"],
                    [kind.into_string(), status.as_str().to_owned()],
                    map,
                );
                let input = serde::de::value::MapAccessDeserializer::new(replay);
                match status.as_str() {
                    "running" => serde::Deserialize::deserialize(input)
                        .map(SessionMessageCompactionDto::Running),
                    "completed" => serde::Deserialize::deserialize(input)
                        .map(SessionMessageCompactionDto::Completed),
                    "failed" => serde::Deserialize::deserialize(input)
                        .map(SessionMessageCompactionDto::Failed),
                    unknown => Err(<A::Error as serde::de::Error>::unknown_variant(
                        unknown,
                        &["running", "completed", "failed"],
                    )),
                }
            }
        }

        deserializer.deserialize_map(CompactionVisitor)
    }
}

impl NamedSchema for SessionMessageCompactionDto {
    const OPENAPI_NAME: &'static str = "Session.Message.Compaction";
}

string_enum! {
    pub enum SessionMessageCompactionCompletedDtoType {
        Compaction => "compaction",
    }
}

closed_object! {
    pub struct SessionMessageCompactionCompletedDtoTime => "inline:SessionMessageCompactionCompletedDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageCompactionCompletedDtoStatus {
        Completed => "completed",
    }
}

string_enum! {
    pub enum SessionMessageCompactionCompletedDtoReason {
        Auto => "auto",
        Manual => "manual",
    }
}

closed_object! {
    named pub struct SessionMessageCompactionCompletedDto => "Session.Message.Compaction.Completed" {
        required kind: SessionMessageCompactionCompletedDtoType => "type",
        required status: SessionMessageCompactionCompletedDtoStatus => "status",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageCompactionCompletedDtoTime => "time",
        required reason: SessionMessageCompactionCompletedDtoReason => "reason",
        required summary: DtoString => "summary",
        required recent: Utf16TextPublic => "recent",
    }
}

string_enum! {
    pub enum SessionMessageCompactionFailedDtoType {
        Compaction => "compaction",
    }
}

closed_object! {
    pub struct SessionMessageCompactionFailedDtoTime => "inline:SessionMessageCompactionFailedDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageCompactionFailedDtoStatus {
        Failed => "failed",
    }
}

string_enum! {
    pub enum SessionMessageCompactionFailedDtoReason {
        Auto => "auto",
        Manual => "manual",
    }
}

closed_object! {
    pub struct SessionMessageCompactionFailedDto => "Session.Message.Compaction.Failed" {
        required kind: SessionMessageCompactionFailedDtoType => "type",
        required status: SessionMessageCompactionFailedDtoStatus => "status",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageCompactionFailedDtoTime => "time",
        required reason: SessionMessageCompactionFailedDtoReason => "reason",
        required error: SessionStructuredErrorDto => "error",
    }
}

string_enum! {
    pub enum SessionMessageCompactionRunningDtoType {
        Compaction => "compaction",
    }
}

closed_object! {
    pub struct SessionMessageCompactionRunningDtoTime => "inline:SessionMessageCompactionRunningDtoTime" {
        required created: FiniteF64 => "created",
    }
}

string_enum! {
    pub enum SessionMessageCompactionRunningDtoStatus {
        Running => "running",
    }
}

string_enum! {
    pub enum SessionMessageCompactionRunningDtoReason {
        Auto => "auto",
        Manual => "manual",
    }
}

closed_object! {
    named pub struct SessionMessageCompactionRunningDto => "Session.Message.Compaction.Running" {
        required kind: SessionMessageCompactionRunningDtoType => "type",
        required status: SessionMessageCompactionRunningDtoStatus => "status",
        required id: WireId<grapt_types::MessageId> => "id",
        optional metadata: OpenObject => "metadata",
        required time: SessionMessageCompactionRunningDtoTime => "time",
        required reason: SessionMessageCompactionRunningDtoReason => "reason",
        required summary: DtoString => "summary",
        required recent: Utf16TextPublic => "recent",
    }
}
