//! The meeting store: session records (`meeting_sessions/<id>/`), their list entries and session
//! locks. Below the meeting workflow, like [`crate::recovery`] for saved captures, so capture
//! retry, the views and MCP read and lock meetings without depending on how a meeting is
//! recorded, summarized or exported. Nothing here imports the meeting workflow.

mod model;
mod session;

pub use model::{
    AnalysisStatus, ChunkStatus, MeetingChunkRecord, MeetingListEntry, MeetingProgress,
    MeetingRecord, MeetingStatus, SavedTask, SpeakerSegment, assemble_chunks_transcript,
    format_human_duration, format_offset_ts,
};
pub(crate) use session::{
    MeetingScan, SessionLock, check_directory, is_safe_single_component, lock_selected,
    lock_session, lock_session_for_drop, scan_meetings,
};
pub use session::{
    generate_meeting_id, list_meeting_entries, list_meeting_sessions, load_meeting_session,
    load_meeting_session_scoped, session_chunks_dir,
};
#[cfg(test)]
pub(crate) use session::{save_meeting_session, session_dir};
