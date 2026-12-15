use crate::wire::catalog::*;
use crate::wire::prelude::*;

string_enum! {
    pub enum SessionPendingUserDtoType {
        User => "user",
    }
}

closed_object! { pub struct SessionPendingListResponseDto => "inline:session-pending-list-response" {
    required data: BoundedVec<SessionPendingInfoDto, 128> => "data",
} }

tagged_union! {
    pub enum SessionPendingInfoDto => "SessionPending.Info", tag "type" {
        User(SessionPendingUserDto) => "user",
        Synthetic(SessionPendingSyntheticDto) => "synthetic",
        Compaction(SessionPendingCompactionDto) => "compaction",
    }
}

string_enum! {
    pub enum SessionPendingUserDtoDelivery {
        Steer => "steer",
        Queue => "queue",
    }
}

// Pending arms emit the discriminator first for the bounded tagged-union decoder.
closed_object! {
    pub struct SessionPendingUserDto => "SessionPending.User" {
        required kind: SessionPendingUserDtoType => "type",
        required admitted_seq: NonNegativeU64 => "admittedSeq",
        required id: WireId<grapt_types::MessageId> => "id",
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        required time_created: FiniteF64 => "timeCreated",
        required data: SessionPendingUserDataDto => "data",
        required delivery: SessionPendingUserDtoDelivery => "delivery",
    }
}

string_enum! {
    pub enum SessionPendingSyntheticDtoType {
        Synthetic => "synthetic",
    }
}

closed_object! {
    pub struct SessionPendingSyntheticDto => "SessionPending.Synthetic" {
        required kind: SessionPendingSyntheticDtoType => "type",
        required admitted_seq: NonNegativeU64 => "admittedSeq",
        required id: WireId<grapt_types::MessageId> => "id",
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        required time_created: FiniteF64 => "timeCreated",
        required data: SessionPendingSyntheticDataDto => "data",
        required delivery: SessionPendingUserDtoDelivery => "delivery",
    }
}

string_enum! {
    pub enum SessionPendingCompactionDtoType {
        Compaction => "compaction",
    }
}

// A user-requested compaction barrier (`SessionPending.Compaction`). It runs
// in the next input's first Step and leaves the pending list when settled.
closed_object! {
    pub struct SessionPendingCompactionDto => "SessionPending.Compaction" {
        required kind: SessionPendingCompactionDtoType => "type",
        required admitted_seq: NonNegativeU64 => "admittedSeq",
        required id: WireId<grapt_types::MessageId> => "id",
        required session_id: WireId<grapt_types::SessionId> => "sessionID",
        required time_created: FiniteF64 => "timeCreated",
    }
}

closed_object! { pub struct CompactRequestDto => "inline:compact-request" {
    optional id: WireId<grapt_types::MessageId> => "id",
    optional instructions: DtoString => "instructions",
} }

closed_object! { pub struct CompactResponseDto => "inline:session-compact-response" {
    required data: SessionPendingCompactionDto => "data",
} }

closed_object! {
    pub struct SessionPendingSyntheticDataDto => "SessionPending.SyntheticData" {
        required text: PromptText => "text",
        optional description: DtoString => "description",
        optional metadata: OpenObject => "metadata",
    }
}

closed_object! {
    pub struct SessionPendingUserDataDto => "SessionPending.UserData" {
        required text: PromptText => "text",
        optional files: BoundedVec<PromptFileAttachmentDto, MAX_PROMPT_FILES> => "files",
        optional agents: BoundedVec<PromptAgentAttachmentDto, MAX_PROMPT_AGENTS> => "agents",
        optional metadata: OpenObject => "metadata",
    }
}
