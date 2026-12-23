//! The chunk-ASR runner shared by live recording, `--file`, the pass after recording and
//! `meeting reprocess`: which chunk goes next, with which hint, and how many requests are in
//! flight (`meeting.asr_concurrency`).
//!
//! # The hint
//!
//! Each request carries the vocabulary and the attendees, and the last 220 characters of the
//! transcript just before the chunk (its *tail*), so a sentence cut at the boundary and the names
//! said earlier carry over. The tail of chunk *i* is the transcript of the latest earlier chunk
//! that has one, and only when every chunk between the two is silent or has failed in this run.
//! While one of them may still produce text (waiting or in flight), chunk *i* gets no tail rather
//! than older text. The tail never comes from a later chunk, so replies that arrive out of order
//! cannot carry text backwards. With one request at a time every earlier chunk is settled when a
//! chunk is sent, so each chunk gets the tail taskvoice 0.1.1 gave it.
//!
//! # Order
//!
//! A chunk whose tail is settled goes first, lowest index first. When none is ready and no more
//! chunks are coming, a free request starts a new run in the middle of the longest stretch of at
//! least two waiting chunks: that chunk goes without a tail, and the chunks after it follow it in
//! order with theirs. Two requests at a time over a file of equal chunks thus leave one chunk
//! without its tail. A single waiting chunk waits for the one before it rather than lose its
//! tail, so a file of two chunks goes one after the other. While chunks are still coming (a
//! recording in progress, a file still being split), no new run starts.
//!
//! Replies land in their own chunk's record, so the transcript is assembled in chunk order
//! however the replies arrive. A chunk that fails stays `Failed` with its audio for the next pass
//! or `meeting reprocess`; transient HTTP failures are retried inside [`AsrClient`] as for any
//! request. Memory holds at most `meeting.asr_concurrency` chunks' audio.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use super::speakers::{label_segments, segment_lines};
use super::store::is_safe_single_component;
use super::{ChunkStatus, MeetingChunkRecord};
use crate::asr::{AsrClient, AsrError, ChunkOptions, ChunkTranscript};
use crate::config::{Config, SpeakerLabels};

/// The most requests `meeting.asr_concurrency` can put in flight at once.
pub(super) const MAX_ASR_CONCURRENCY: usize = 8;

/// How meeting chunks reach the speech-to-text side: the client, how many chunks may be in
/// flight at once, and whether to ask for speaker labels.
#[derive(Clone, Copy)]
pub(super) struct ChunkAsr<'a> {
    pub(super) client: &'a AsrClient,
    pub(super) parallel: usize,
    pub(super) speakers: SpeakerLabels,
}

impl<'a> ChunkAsr<'a> {
    /// `meeting.asr_concurrency` (0 counts as 1, at most [`MAX_ASR_CONCURRENCY`]); an
    /// `asr.command` transcribes one chunk at a time, since every run loads its own model.
    pub(super) fn new(cfg: &Config, client: &'a AsrClient) -> Self {
        let parallel = if client.uses_command() {
            1
        } else {
            cfg.meeting.asr_concurrency.clamp(1, MAX_ASR_CONCURRENCY)
        };
        Self {
            client,
            parallel,
            speakers: cfg.meeting.speakers,
        }
    }
}

/// Where a chunk stands in this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Turn {
    /// To be sent.
    Waiting,
    /// In flight.
    Sent,
    /// Transcribed, silent, or failed: nothing more happens to it in this run.
    Settled,
}

/// Which chunk to send next and with which tail; see the module documentation. Positions are
/// indexes into the meeting's chunk list, which only grows at the end.
#[derive(Debug)]
pub(super) struct Schedule {
    turns: Vec<Turn>,
    parallel: usize,
    in_flight: usize,
}

impl Schedule {
    pub(super) fn new(parallel: usize) -> Self {
        Self {
            turns: Vec::new(),
            parallel: parallel.max(1),
            in_flight: 0,
        }
    }

    /// Take in the chunks added since the last call: pending and failed chunks with audio wait to
    /// be sent; one without usable audio fails now.
    pub(super) fn sync(&mut self, chunks: &mut [MeetingChunkRecord]) {
        for chunk in chunks.iter_mut().skip(self.turns.len()) {
            let turn = match (chunk.status, chunk.audio_filename.as_deref()) {
                (ChunkStatus::Pending | ChunkStatus::Failed, None) => {
                    chunk.status = ChunkStatus::Failed;
                    Turn::Settled
                }
                (ChunkStatus::Pending | ChunkStatus::Failed, Some(name))
                    if !is_safe_single_component(name) =>
                {
                    chunk.status = ChunkStatus::Failed;
                    chunk.error = Some("invalid chunk filename".to_string());
                    Turn::Settled
                }
                (ChunkStatus::Pending | ChunkStatus::Failed, Some(_)) => Turn::Waiting,
                _ => Turn::Settled,
            };
            self.turns.push(turn);
        }
    }

    /// The chunk whose transcript gives chunk `pos` its tail: `Some(Some(j))`, `Some(None)` when
    /// no earlier chunk has text, `None` while an earlier chunk that may still produce text is
    /// waiting or in flight.
    fn tail_source(&self, chunks: &[MeetingChunkRecord], pos: usize) -> Option<Option<usize>> {
        for j in (0..pos).rev() {
            match (self.turns.get(j).copied(), chunks[j].status) {
                (Some(Turn::Settled), ChunkStatus::Transcribed) => return Some(Some(j)),
                (Some(Turn::Settled), _) => {}
                (Some(Turn::Waiting | Turn::Sent) | None, _) => return None,
            }
        }
        Some(None)
    }

    /// The tail chunk `pos` is sent with, per [`Self::tail_source`]. For diarized chunks, joins
    /// the plain spoken text of the segments so `[mm:ss] Speaker N:` markup is never fed back
    /// into the ASR prompt.
    pub(super) fn tail<'c>(
        &self,
        chunks: &'c [MeetingChunkRecord],
        pos: usize,
    ) -> Option<std::borrow::Cow<'c, str>> {
        let j = self.tail_source(chunks, pos).flatten()?;
        let chunk = &chunks[j];
        if !chunk.segments.is_empty() {
            let plain: Vec<&str> = chunk.segments.iter().map(|s| s.text.as_str()).collect();
            let joined = plain.join(" ");
            return (!joined.is_empty()).then_some(std::borrow::Cow::Owned(joined));
        }
        chunk.transcript.as_deref().map(std::borrow::Cow::Borrowed)
    }

    /// The next chunk to send, if a request is free: the lowest waiting chunk whose tail is
    /// settled, else, when `more_coming` is false, the middle of the longest stretch of at least
    /// two waiting chunks.
    pub(super) fn next(&self, chunks: &[MeetingChunkRecord], more_coming: bool) -> Option<usize> {
        if self.in_flight >= self.parallel {
            return None;
        }
        let ready = (0..self.turns.len()).find(|&pos| {
            self.turns[pos] == Turn::Waiting && self.tail_source(chunks, pos).is_some()
        });
        if ready.is_some() || more_coming {
            return ready;
        }
        let mut longest: Option<(usize, usize)> = None;
        let mut pos = 0;
        while pos < self.turns.len() {
            if self.turns[pos] != Turn::Waiting {
                pos += 1;
                continue;
            }
            let start = pos;
            while pos < self.turns.len() && self.turns[pos] == Turn::Waiting {
                pos += 1;
            }
            if longest.is_none_or(|(_, len)| pos - start > len) {
                longest = Some((start, pos - start));
            }
        }
        longest
            .filter(|&(_, len)| len >= 2)
            .map(|(start, len)| start + len / 2)
    }

    pub(super) fn mark_sent(&mut self, pos: usize) {
        self.turns[pos] = Turn::Sent;
        self.in_flight += 1;
    }

    pub(super) fn settle(&mut self, pos: usize) {
        if self.turns[pos] == Turn::Sent {
            self.in_flight -= 1;
        }
        self.turns[pos] = Turn::Settled;
    }

    /// Requests in flight.
    pub(super) fn in_flight(&self) -> usize {
        self.in_flight
    }

    /// Positions of the chunks in flight.
    fn sent(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.turns.len()).filter(|&pos| self.turns[pos] == Turn::Sent)
    }
}

/// Bytes per second of the chunks taskvoice writes: 16 kHz, mono, 16 bit.
const CHUNK_BYTES_PER_SEC: f64 = 32_000.0;

/// Seconds of audio in `chunk`: from its offsets, else (a chunk rebuilt from the file found on
/// disk has none) from the size of its file.
fn chunk_audio_secs(chunk: &MeetingChunkRecord, chunks_dir: &std::path::Path) -> f64 {
    let secs = chunk.end_secs - chunk.start_secs;
    if secs > 0.0 {
        return secs;
    }
    chunk
        .audio_filename
        .as_deref()
        .and_then(|name| fs::symlink_metadata(chunks_dir.join(name)).ok())
        .map_or(0.0, |meta| meta.len() as f64 / CHUNK_BYTES_PER_SEC)
}

/// What transcribing one chunk returned.
pub(super) enum ChunkResult {
    Transcribed(ChunkTranscript),
    /// The ASR server reported no speech (`AsrError::EmptyTranscript`): mark the chunk silent
    /// instead of failed so quiet stretches do not taint a meeting as `partial-asr`.
    Silent,
    Failed(String),
}

/// One chunk's answer.
pub(super) struct Reply {
    /// Position in the meeting's chunk list.
    pos: usize,
    /// The chunk's index, to check `pos` against.
    index: usize,
    /// The transcript, silence, or why there is none (no transcript text).
    pub(super) result: ChunkResult,
    /// How long the request took.
    pub(super) elapsed: Duration,
}

/// Sends a meeting's chunks per its [`Schedule`] and hands back the replies as they come.
/// Dropping it aborts the requests in flight; their chunks stay as they were on disk.
pub(super) struct ChunkRunner {
    client: AsrClient,
    speakers: SpeakerLabels,
    chunks_dir: PathBuf,
    vocabulary: Vec<String>,
    schedule: Schedule,
    tasks: JoinSet<Reply>,
}

impl ChunkRunner {
    pub(super) fn new(asr: ChunkAsr<'_>, chunks_dir: PathBuf, vocabulary: &[String]) -> Self {
        Self {
            client: asr.client.clone(),
            speakers: asr.speakers,
            chunks_dir,
            vocabulary: vocabulary.to_vec(),
            schedule: Schedule::new(asr.parallel),
            tasks: JoinSet::new(),
        }
    }

    /// Send every chunk the schedule allows now. `more_coming` is true while chunks may still
    /// be added at the end.
    pub(super) fn send_ready(
        &mut self,
        chunks: &mut [MeetingChunkRecord],
        attendees: &[String],
        more_coming: bool,
    ) {
        self.schedule.sync(chunks);
        while let Some(pos) = self.schedule.next(chunks, more_coming) {
            let tail = self.schedule.tail(chunks, pos);
            let prompt =
                AsrClient::format_meeting_prompt(&self.vocabulary, attendees, tail.as_deref());
            // A server that takes requests one at a time gets to this one after those in flight.
            let audio_ahead_secs = self
                .schedule
                .sent()
                .map(|sent| chunk_audio_secs(&chunks[sent], &self.chunks_dir))
                .sum();
            self.schedule.mark_sent(pos);
            let chunk = &chunks[pos];
            let index = chunk.index;
            // `sync` only lets chunks with a safe file name wait.
            let name = chunk.audio_filename.clone().unwrap_or_default();
            let path = self.chunks_dir.join(&name);
            let client = self.client.clone();
            let speakers = self.speakers;
            self.tasks.spawn(async move {
                let started = Instant::now();
                let result = match read_chunk(path).await {
                    Ok(bytes) => {
                        let options = ChunkOptions {
                            prompt: prompt.as_deref(),
                            speakers,
                            audio_ahead_secs,
                        };
                        match client.transcribe_chunk(bytes, &name, options).await {
                            Ok(transcript) => ChunkResult::Transcribed(transcript),
                            Err(AsrError::EmptyTranscript) => ChunkResult::Silent,
                            Err(err) => ChunkResult::Failed(err.to_string()),
                        }
                    }
                    Err(why) => ChunkResult::Failed(format!("{why} {name}")),
                };
                Reply {
                    pos,
                    index,
                    result,
                    elapsed: started.elapsed(),
                }
            });
        }
    }

    /// Whether a request is in flight.
    pub(super) fn busy(&self) -> bool {
        self.schedule.in_flight() > 0
    }

    /// The next reply; pending forever while nothing is in flight, so it can sit in a `select!`
    /// guarded by [`Self::busy`].
    pub(super) async fn next_reply(&mut self) -> Reply {
        loop {
            match self.tasks.join_next().await {
                Some(Ok(reply)) => return reply,
                Some(Err(err)) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
                Some(Err(_)) => {}
                None => std::future::pending::<()>().await,
            }
        }
    }

    /// Record `reply` in its chunk.
    pub(super) fn apply(&mut self, chunks: &mut [MeetingChunkRecord], reply: Reply) {
        self.schedule.settle(reply.pos);
        let Some(chunk) = chunks.get_mut(reply.pos).filter(|c| c.index == reply.index) else {
            return;
        };
        match reply.result {
            ChunkResult::Transcribed(reply) => {
                chunk.status = ChunkStatus::Transcribed;
                chunk.segments = label_segments(chunk.start_secs, &reply.segments);
                chunk.transcript = Some(if chunk.segments.is_empty() {
                    reply.text
                } else {
                    segment_lines(&chunk.segments)
                });
                chunk.error = None;
            }
            ChunkResult::Silent => {
                chunk.status = ChunkStatus::Silent;
                chunk.segments.clear();
                chunk.transcript = None;
                chunk.error = None;
            }
            ChunkResult::Failed(why) => {
                chunk.status = ChunkStatus::Failed;
                chunk.error = Some(why);
            }
        }
    }

    /// Stop every request in flight; their chunks keep their status.
    pub(super) fn abort(&mut self) {
        self.tasks.abort_all();
    }
}

/// A chunk's audio, refusing a symlink or anything but a regular file.
async fn read_chunk(path: PathBuf) -> Result<Vec<u8>, &'static str> {
    tokio::task::spawn_blocking(move || {
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => return Err("refusing symlinked or invalid chunk file"),
            Err(_) => return Err("missing audio chunk"),
            Ok(_) => {}
        }
        fs::read(&path).map_err(|_| "missing audio chunk")
    })
    .await
    .unwrap_or(Err("missing audio chunk"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(index: usize, status: ChunkStatus, text: Option<&str>) -> MeetingChunkRecord {
        MeetingChunkRecord {
            index,
            start_secs: index as f64 * 120.0,
            end_secs: (index + 1) as f64 * 120.0,
            audio_filename: Some(format!("chunk_{index:04}.wav")),
            status,
            transcript: text.map(str::to_string),
            error: None,
            segments: Vec::new(),
        }
    }

    /// Plays a run to the end: `pick` chooses which in-flight chunk answers next (by its place
    /// among those in flight), each answer being `t<i>`, or a failure for chunks in `fails`.
    /// Returns, per send, the chunk and the tail it was sent with.
    fn play(
        chunks: &mut [MeetingChunkRecord],
        parallel: usize,
        fails: &[usize],
        mut pick: impl FnMut(&[usize]) -> usize,
    ) -> Vec<(usize, Option<String>)> {
        let mut schedule = Schedule::new(parallel);
        schedule.sync(chunks);
        let mut sent = Vec::new();
        let mut flying: Vec<usize> = Vec::new();
        loop {
            while let Some(pos) = schedule.next(chunks, false) {
                sent.push((
                    pos,
                    schedule.tail(chunks, pos).map(std::borrow::Cow::into_owned),
                ));
                schedule.mark_sent(pos);
                flying.push(pos);
            }
            assert!(flying.len() <= parallel, "more than {parallel} in flight");
            if flying.is_empty() {
                return sent;
            }
            let pos = flying.remove(pick(&flying));
            schedule.settle(pos);
            if fails.contains(&pos) {
                chunks[pos].status = ChunkStatus::Failed;
            } else {
                chunks[pos].status = ChunkStatus::Transcribed;
                chunks[pos].transcript = Some(format!("t{pos}"));
            }
        }
    }

    fn pending(n: usize) -> Vec<MeetingChunkRecord> {
        (0..n)
            .map(|i| chunk(i, ChunkStatus::Pending, None))
            .collect()
    }

    /// The tail chunk `pos` must get when everything before it is settled: the latest earlier
    /// transcript, skipping silent and failed chunks (taskvoice 0.1.1's rule).
    fn sequential_tail(chunks: &[MeetingChunkRecord], pos: usize) -> Option<String> {
        chunks[..pos]
            .iter()
            .rev()
            .find(|c| c.status == ChunkStatus::Transcribed)
            .and_then(|c| c.transcript.clone())
    }

    #[test]
    fn one_at_a_time_sends_in_order_with_the_tail_of_the_latest_transcript() {
        // Every mix of transcribed, silent, failed-before and pending chunks, five long.
        let states = [
            ChunkStatus::Pending,
            ChunkStatus::Failed,
            ChunkStatus::Silent,
            ChunkStatus::Transcribed,
        ];
        for code in 0..4usize.pow(5) {
            for fails in [vec![], vec![1], vec![0, 3]] {
                let mut chunks: Vec<_> = (0..5)
                    .map(|i| {
                        let status = states[code / 4usize.pow(i as u32) % 4];
                        let text = (status == ChunkStatus::Transcribed).then(|| format!("old{i}"));
                        chunk(i, status, text.as_deref())
                    })
                    .collect();
                let before = chunks.clone();
                let sent = play(&mut chunks, 1, &fails, |_| 0);
                let order: Vec<usize> = sent.iter().map(|(pos, _)| *pos).collect();
                let expected: Vec<usize> = (0..5)
                    .filter(|&i| {
                        matches!(before[i].status, ChunkStatus::Pending | ChunkStatus::Failed)
                    })
                    .collect();
                assert_eq!(order, expected, "{code} {fails:?}");
                // The tail is what a sequential pass over the chunks as they were then gives.
                let mut replay = before.clone();
                for (pos, tail) in &sent {
                    assert_eq!(
                        *tail,
                        sequential_tail(&replay, *pos),
                        "{code} {fails:?} {pos}"
                    );
                    replay[*pos] = chunks[*pos].clone();
                }
            }
        }
    }

    #[test]
    fn out_of_order_replies_never_give_a_chunk_text_that_is_not_directly_before_it() {
        // Every order in which up to three in-flight requests may answer, with and without a
        // failure: a tail is always the latest earlier transcript with nothing unsettled between.
        for parallel in 1..=4 {
            for seed in 0..200u64 {
                for fails in [vec![], vec![2], vec![0, 5]] {
                    let mut chunks = pending(8);
                    chunks[4].status = ChunkStatus::Silent;
                    let mut state = seed;
                    let sent = play(&mut chunks, parallel, &fails, |flying| {
                        state = state
                            .wrapping_mul(6_364_136_223_846_793_005)
                            .wrapping_add(1);
                        (state >> 33) as usize % flying.len()
                    });
                    let mut order: Vec<usize> = sent.iter().map(|(pos, _)| *pos).collect();
                    order.sort_unstable();
                    assert_eq!(order, [0, 1, 2, 3, 5, 6, 7], "each chunk is sent once");
                    for (pos, tail) in &sent {
                        let Some(tail) = tail else { continue };
                        let source: usize = tail[1..].parse().unwrap();
                        assert!(source < *pos, "tail from a later chunk: {pos} got {tail}");
                        assert!(!fails.contains(&source));
                        // Everything between was settled as silent or failed when it was sent,
                        // which `play` cannot see afterwards; at least nothing between it has text.
                        assert!(
                            (source + 1..*pos).all(|k| k == 4 || fails.contains(&k)),
                            "{pos} got the tail of {source} across a chunk with text"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn two_at_a_time_over_a_file_leaves_one_chunk_without_its_tail() {
        let mut chunks = pending(6);
        // Equal durations: the request sent first answers first.
        let sent = play(&mut chunks, 2, &[], |_| 0);
        let without: Vec<usize> = sent
            .iter()
            .filter(|(pos, tail)| *pos > 0 && tail.is_none())
            .map(|(pos, _)| *pos)
            .collect();
        assert_eq!(without, [3], "{sent:?}");
        assert_eq!(&sent[..2], &[(0, None), (3, None)]);
        for (pos, tail) in &sent {
            if *pos != 0 && *pos != 3 {
                assert_eq!(tail.as_deref(), Some(format!("t{}", pos - 1).as_str()));
            }
        }
    }

    #[test]
    fn while_chunks_are_still_coming_a_chunk_waits_for_the_one_before_it() {
        let mut chunks = pending(3);
        let mut schedule = Schedule::new(4);
        schedule.sync(&mut chunks);
        assert_eq!(schedule.next(&chunks, true), Some(0));
        schedule.mark_sent(0);
        assert_eq!(schedule.next(&chunks, true), None);
        // Once nothing more is coming, a stretch of two splits; a single chunk waits for its tail.
        assert_eq!(schedule.next(&chunks, false), Some(2));
        schedule.mark_sent(2);
        assert_eq!(schedule.next(&chunks, false), None);
        assert_eq!(schedule.in_flight(), 2);
        schedule.settle(0);
        assert_eq!(schedule.next(&chunks, false), Some(1));
    }

    #[test]
    fn a_file_of_two_chunks_goes_one_after_the_other_with_its_tail() {
        let mut chunks = pending(2);
        let sent = play(&mut chunks, 4, &[], |_| 0);
        assert_eq!(sent, [(0, None), (1, Some("t0".to_string()))]);
    }

    #[test]
    fn chunks_without_usable_audio_fail_without_a_request() {
        let mut chunks = pending(3);
        chunks[0].audio_filename = None;
        chunks[1].audio_filename = Some("../escape.wav".into());
        let mut schedule = Schedule::new(2);
        schedule.sync(&mut chunks);
        assert_eq!(chunks[0].status, ChunkStatus::Failed);
        assert_eq!(chunks[1].error.as_deref(), Some("invalid chunk filename"));
        assert_eq!(schedule.next(&chunks, false), Some(2));
    }

    /// A server that works through requests one at a time reaches the second only after the
    /// first, so the second gets the first one's time as well: a server slower than real time
    /// must not time out just because two chunks are sent at once.
    #[tokio::test]
    async fn a_chunk_sent_behind_another_gets_that_ones_time_too() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"text": "words"}))
                    .set_delay(Duration::from_millis(800)),
            )
            .mount(&server)
            .await;
        let client = AsrClient::new(crate::config::AsrConfig {
            base_url: format!("{}/v1", server.uri()),
            ..crate::config::AsrConfig::default()
        })
        .unwrap()
        .with_test_timing(crate::http::tests::FAST_RETRIES, Duration::from_millis(300));
        let dir = tempfile::tempdir().unwrap();
        // Bytes of unknown length get the 300 ms minimum alone, less than the server takes.
        let mut chunks = pending(4);
        for chunk in &chunks {
            let name = chunk.audio_filename.as_deref().unwrap();
            fs::write(dir.path().join(name), b"RIFF\0\0\0\0WAVEjunk").unwrap();
        }
        let asr = ChunkAsr {
            client: &client,
            parallel: 2,
            speakers: SpeakerLabels::Off,
        };
        let mut runner = ChunkRunner::new(asr, dir.path().to_path_buf(), &[]);
        runner.send_ready(&mut chunks, &[], false);
        assert_eq!(runner.schedule.sent().collect::<Vec<_>>(), [0, 2]);
        for _ in 0..2 {
            let reply = runner.next_reply().await;
            runner.apply(&mut chunks, reply);
        }
        let error = chunks[0].error.as_deref().unwrap();
        assert!(error.contains("did not answer within"), "{error}");
        assert_eq!(chunks[2].transcript.as_deref(), Some("words"));

        // Without offsets the file's size tells the length.
        fs::write(dir.path().join("sized.wav"), vec![0u8; 64_000]).unwrap();
        let rebuilt = MeetingChunkRecord {
            start_secs: 0.0,
            end_secs: 0.0,
            audio_filename: Some("sized.wav".into()),
            ..chunks[1].clone()
        };
        assert_eq!(chunk_audio_secs(&rebuilt, dir.path()), 2.0);
    }

    #[test]
    fn tail_strips_speaker_and_timestamp_markup_before_prompting_next_chunk() {
        let mut chunks = pending(2);
        chunks[0].status = ChunkStatus::Transcribed;
        chunks[0].transcript = Some(
            "[00:00] Speaker 1: Let us review the schedule.\n[00:04] Speaker 2: Sounds good."
                .into(),
        );
        chunks[0].segments = vec![
            crate::meeting::store::SpeakerSegment {
                start_secs: 0.0,
                end_secs: 4.0,
                speaker: "Speaker 1".into(),
                text: "Let us review the schedule.".into(),
            },
            crate::meeting::store::SpeakerSegment {
                start_secs: 4.0,
                end_secs: 6.0,
                speaker: "Speaker 2".into(),
                text: "Sounds good.".into(),
            },
        ];
        let mut schedule = Schedule::new(2);
        schedule.sync(&mut chunks);
        let tail = schedule.tail(&chunks, 1).unwrap();
        assert_eq!(tail.as_ref(), "Let us review the schedule. Sounds good.");
        assert!(!tail.contains("Speaker"));
        assert!(!tail.contains("[00:"));
    }
}
