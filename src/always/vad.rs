#![allow(unused_imports)]

use anyhow::{Context, Result};
use futures::StreamExt;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::always::audio::{self, FRAME_BYTES, FRAME_MS, FRAME_SAMPLES};
use crate::always::config::AlwaysConfig;
use crate::always::event;
use crate::always::keyboard;
use crate::always::log::{Event, Logger};
use crate::always::pause;
use crate::always::vad_silero::SileroVad;
use crate::stt::Transcriber;

/// Speculative transcription slot with a generation counter so late
/// writes from discarded speculation threads cannot poison the slot.
struct SpeculationSlot {
    generation: AtomicU32,
    result: Mutex<Option<Result<crate::stt::TranscriptionResult>>>,
}

impl SpeculationSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            generation: AtomicU32::new(0),
            result: Mutex::new(None),
        })
    }

    fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        *self.result.lock() = None;
    }

    fn current_generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    fn store_if_current(&self, captured_gen: u32, value: Result<crate::stt::TranscriptionResult>) {
        if captured_gen == self.generation.load(Ordering::Acquire) {
            *self.result.lock() = Some(value);
        }
    }

    fn take(&self) -> Option<Result<crate::stt::TranscriptionResult>> {
        self.result.lock().take()
    }

    /// Non-consuming look at the speculative transcript text. Used by the
    /// adaptive mid-sentence extension to inspect the text while leaving
    /// the result in place for the finalize path. Returns `None` while
    /// the speculation is still in flight, failed, or was invalidated.
    fn peek_text(&self) -> Option<String> {
        match self.result.lock().as_ref() {
            Some(Ok(r)) if !r.text.is_empty() => Some(r.text.clone()),
            _ => None,
        }
    }

    /// Has ANY speculation outcome (success or error) landed? Lets the
    /// adaptive decision grace stop waiting as soon as the thread reports,
    /// instead of burning the full grace on a failed transcription.
    fn peek_ready(&self) -> bool {
        self.result.lock().is_some()
    }
}

/// Per-utterance latency capture points, consumed by the
/// `latency_breakdown` log line in `event_loop` so regressions in the
/// speech-end → paste path are visible in production logs.
pub struct UtteranceTiming {
    /// When the final-silence (or max-frames) cut fired — the moment the
    /// user is considered done speaking.
    pub speech_end_at: std::time::Instant,
    /// When the transcription result became available to the main loop
    /// (speculation slot taken or fresh transcription returned).
    pub stt_done_at: std::time::Instant,
    /// Whether the speculative transcription result was used.
    pub speculation_used: bool,
}

pub enum RecordResult {
    Speech {
        text: String,
        energy: f64,
        transcription: crate::stt::TranscriptionResult,
        timing: UtteranceTiming,
    },
    Silence,
    DroppedLowEnergy {
        energy: f64,
    },
    DroppedNoise {
        raw: String,
    },
    /// "My Voice" gate: the utterance's speaker embedding scored below
    /// the enrolled-voiceprint threshold — not the enrolled user
    /// (movie dialogue, music vocals, another person). Discarded
    /// before any STT spend.
    DroppedSpeaker {
        score: f32,
    },
    /// Another app (SuperWhisper, Zoom, FaceTime, …) took the microphone
    /// while this utterance was being captured. Recording stops on the
    /// spot so the two apps never transcribe the same speech, but the
    /// words captured up to that point are still transcribed and
    /// reported — they are just never pasted, because the other app is
    /// about to paste its own take of the same audio.
    PreemptedByMicConflict {
        text: String,
    },
    Timeout,
}

/// Operational "My Voice" gate for one utterance.
struct SpeakerGate {
    embedder: std::sync::Arc<crate::always::speaker_embed::SpeakerEmbedder>,
    voiceprint: std::sync::Arc<crate::always::voiceprint::VoiceProfile>,
    threshold: f32,
    /// Mic the utterance is captured from (credited on adoption).
    device: Option<crate::always::input_device::InputDevice>,
}

struct SpeakerGateContext {
    requested: bool,
    gate: Option<SpeakerGate>,
}

fn speaker_gate_dependencies_ready(
    enabled: bool,
    profile_complete: bool,
    embedder_ready: bool,
) -> bool {
    enabled && profile_complete && embedder_ready
}

fn speaker_gate_allows_score(score: Option<f32>, threshold: f32) -> bool {
    score.is_some_and(|score| score >= threshold)
}

fn speaker_gate_allows_transcription(requested: bool, score: Option<f32>, threshold: f32) -> bool {
    !requested || speaker_gate_allows_score(score, threshold)
}

/// Speaker-gate enforcement. `true` = "My Voice" is enforced: an utterance that
/// doesn't verify as the enrolled user is dropped (and its trailing foreign
/// audio trimmed). This is what keeps Always listening ONLY to the user — a
/// YouTube video / another person in the room must NOT be transcribed or pasted.
/// (A brief fail-open experiment set this false and let every voice through;
/// that was wrong. The genuine data-loss was the hallucination filter, fixed
/// elsewhere.) The threshold is `cfg.speaker_gate_threshold` (a pref); lower it
/// if the user's own voice sits too close to the cutoff, rather than disabling.
const SPEAKER_GATE_ENFORCE_DROP: bool = true;

fn speaker_gate_allows_stt(requested: bool, speaker_verified: bool) -> bool {
    // "Only me": when the gate is requested, STT/speculation/preview must wait
    // until the enrolled user is verified, so a foreign voice never even
    // transcribes or streams a preview.
    !requested || speaker_verified
}

fn speaker_gate_ctx(cfg: &AlwaysConfig) -> SpeakerGateContext {
    if !cfg.speaker_gate_enabled {
        return SpeakerGateContext {
            requested: false,
            gate: None,
        };
    }
    let selection = crate::always::voiceprint::selection();
    let device = selection.as_ref().and_then(|s| s.device.clone());
    let profile = selection.map(|s| s.profile);
    let profile_complete = profile
        .as_ref()
        .is_some_and(|profile| profile.is_complete());
    let requested = cfg.speaker_gate_enabled && profile_complete;
    let embedder = if requested {
        crate::always::speaker_embed::global()
    } else {
        None
    };
    let ready = speaker_gate_dependencies_ready(
        cfg.speaker_gate_enabled,
        profile_complete,
        embedder.is_some(),
    );
    let gate = ready.then(|| SpeakerGate {
        embedder: embedder.expect("ready speaker gate must have an embedder"),
        voiceprint: profile.expect("ready speaker gate must have a voiceprint"),
        threshold: cfg.speaker_gate_threshold as f32,
        device,
    });
    SpeakerGateContext { requested, gate }
}

pub(crate) fn speaker_gate_ready(cfg: &AlwaysConfig) -> bool {
    speaker_gate_ctx(cfg).gate.is_some()
}

/// Score `samples` against the enrolled voiceprint. `None` means the
/// speaker could not be verified; gated callers must not treat it as a
/// match.
///
/// Also returns the embedding the score was computed from (the
/// recent-impostor cohort needs it — see `speaker_trim`).
fn speaker_gate_embed_score(gate: &SpeakerGate, samples: &[i16]) -> Option<(f32, Vec<f32>)> {
    let started = std::time::Instant::now();
    match gate.embedder.embed(samples) {
        Ok(e) => {
            let (enrolled, matched) = best_voiceprint_match(&e, &gate.voiceprint);
            // Adaptive extension: the user's own recently accepted
            // utterances (see voiceprint::remember_accepted). Never scores
            // below the enrolled-only behaviour, and only lifts a window
            // that is already near the enrolled voice (video leak fix).
            let recent = crate::always::voiceprint::recent_accepted()
                .iter()
                .filter(|r| r.len() == e.len())
                .map(|r| crate::always::speaker_embed::cosine(&e, r))
                .fold(f32::MIN, f32::max);
            let (score, lifted) = crate::always::voiceprint::lift_with_recent(enrolled, recent);
            let matched = if lifted { "recent" } else { matched };
            // Info, not debug: the embedding sits on the badge's critical
            // path under "My Voice", so its cost must be visible in
            // production logs.
            tracing::info!(
                score,
                enrolled,
                matched,
                elapsed_ms = started.elapsed().as_millis() as u64,
                audio_secs = samples.len() as f64 / 16_000.0,
                "speaker_gate_scored"
            );
            Some((score, e))
        }
        Err(err) => {
            tracing::warn!(error = %err, "speaker_gate_embed_failed");
            None
        }
    }
}

/// Feed an accepted utterance into the adaptive own-voice pool, off the
/// capture thread. Admitted only when it clears the threshold against
/// the ENROLLED profile alone (drift guard — the pool can never chain
/// away from the enrolled voice) and carries >= 1.5 s of voice.
fn speaker_gate_admit_accepted(gate: &SpeakerGate, samples: &[i16], voiced_samples: usize) {
    if voiced_samples < SPEAKER_TAIL_WINDOW_SAMPLES {
        return;
    }
    let samples = speaker_gate_whole_window(samples).to_vec();
    let embedder = Arc::clone(&gate.embedder);
    let voiceprint = Arc::clone(&gate.voiceprint);
    let threshold = gate.threshold;
    let device = gate.device.clone();
    std::thread::spawn(move || {
        let Ok(e) = embedder.embed(&samples) else {
            return;
        };
        let (enrolled, _) = best_voiceprint_match(&e, &voiceprint);
        if enrolled >= threshold {
            crate::always::voiceprint::remember_accepted(e);
            tracing::debug!(enrolled, "speaker_gate_pool_admitted");
            // An unassigned (pre-per-mic) voiceprint is claimed by the mic it
            // keeps verifying the user on.
            // Credit the mic the utterance was captured on, not whichever is
            // live by the time this embedding finished.
            if crate::always::voiceprint::note_verified(device.as_ref(), &voiceprint) {
                crate::always::event::global_broadcaster().voice_profile_status(true);
            }
        }
    });
}

/// A rejected utterance becomes a recent impostor (cohort member) when it
/// was clearly not the user — see `speaker_trim::remember_foreign` for
/// the admission guards.
fn speaker_gate_remember_foreign(embedding: Option<&Vec<f32>>, score: f32) {
    if let Some(e) = embedding
        && crate::always::speaker_trim::remember_foreign(e.clone(), score)
    {
        tracing::info!(score, "speaker_gate_cohort_admitted");
    }
}

/// System audio (music, video) is currently playing. Set by the UDS
/// `NotifySystemAudioState` handler even when the My Voice gate makes it
/// skip the audio-output pause. While media plays the user's own voice
/// scores lower (it is mixed with the media), so the early drop waits
/// for more evidence — see `speaker_gate_reject_from`.
static MEDIA_PLAYING: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_media_playing(playing: bool) {
    MEDIA_PLAYING.store(playing, Ordering::Relaxed);
}

/// Voiced audio after which failing unverified windows start building
/// the reject streak. 2 s normally; 4.25 s while media plays, so the
/// drop lands at ~5 s of voice instead of ~2.75 s. Measured on own
/// voice over music/TTS speech: pass rate within the budget 0.72 → 0.84
/// (0 dB music) and 0.60 → 0.76 (5 dB speech) with the adaptive pool;
/// strangers stay at 0 accepts — the threshold is unchanged, only the
/// time to decide grows. Cost: background media holds the (invisible,
/// unverified) recording ~2 s longer before it is discarded.
fn speaker_gate_reject_from(media_playing: bool) -> usize {
    if media_playing {
        SPEAKER_GATE_EARLY_SAMPLES_MEDIA
    } else {
        SPEAKER_GATE_EARLY_SAMPLES
    }
}

const SPEAKER_GATE_EARLY_SAMPLES_MEDIA: usize = 68_000;

/// Capture-path slack added before the scored audio's start: the helper
/// delivers in ~100 ms bursts behind the voice processor, and its stderr
/// line about the engage edge is read asynchronously.
const AEC_EDGE_GUARD: std::time::Duration = std::time::Duration::from_millis(500);

/// Did the echo canceller switch from bypass to engaged (because another
/// process started playing) while — or just before the end of — the audio
/// a speaker verdict was computed on? Then that audio holds the first
/// moments of the new playback UNCANCELLED (the helper engages in reaction
/// to the output starting, and the canceller needs time to converge), and
/// a voice in it may be the video's. Measured 2026-10-14 11:25:16Z: a
/// YouTube narrator verified at 0.581 on exactly such a window, while every
/// narrator window after convergence scored 0.15–0.21 and the user's own
/// verified scores over the same video were 0.516–0.685 — a threshold
/// cannot separate them, the transition can. Such a verdict is neither a
/// pass nor a fail: later windows (cancelled audio) decide.
fn gate_audio_straddles_aec_engage(
    audio_started_at: std::time::Instant,
    verdict_at: std::time::Instant,
    engaged_at: Option<std::time::Instant>,
) -> bool {
    let Some(engaged) = engaged_at else {
        return false;
    };
    let from = audio_started_at
        .checked_sub(AEC_EDGE_GUARD)
        .unwrap_or(audio_started_at);
    engaged > from && engaged <= verdict_at
}

/// What an in-flight speaker check was scoring, so its verdict is
/// applied with the right semantics when it lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateJobKind {
    /// Trailing ladder window (unverified ladder or verified tail monitor).
    Window,
    /// Whole-utterance re-score after a sustained window-mismatch streak:
    /// the accumulated evidence decides, not the last noisy window.
    Decisive,
    /// Whole-utterance score at a tentative pause before speculation.
    Tentative,
}

/// A speaker check running OFF the capture thread.
///
/// Embedding a 1.5 s window costs 146–330 ms on this model (measured
/// offline, 2026-10-14) — not the ~30–50 ms the ladder was tuned for.
/// Run inline, every unverified check stalled the frame loop for that
/// long while audio queued in rec's pipe, so the loop fell further
/// behind real time with each check: observed voice→early-reject wall
/// time p50 3.79 s for a decision that needs 2.75 s of audio, and
/// onset→verified p95 4.2 s. The loop now submits a snapshot and keeps
/// reading frames; the verdict is applied on the first frame after it
/// lands (at most one job in flight per utterance).
struct GateJob {
    kind: GateJobKind,
    rx: std::sync::mpsc::Receiver<Option<f32>>,
    /// `speech_samples.len()` when submitted — the boundary a passing
    /// verdict confirms (tail-cut point).
    len_at_submit: usize,
    /// `committed_samples` when submitted. A chunk flush in between
    /// drained the buffer the boundary points into → verdict is stale.
    committed_at_submit: usize,
    /// `voiced_samples` when submitted (early-streak eligibility).
    voiced_at_submit: usize,
    /// Wall time the scored audio began (submit time minus its length):
    /// a verdict on audio that straddles an echo-canceller engage edge
    /// is not trusted — see [`gate_audio_straddles_aec_engage`].
    audio_started_at: std::time::Instant,
    /// Samples scored (window = `len_at_submit - scored_len ..
    /// len_at_submit` of the live buffer) — for the segment timeline.
    scored_len: usize,
    /// Set by the worker BEFORE the score is sent: the embedding and its
    /// similarity to the recent-impostor cohort (`speaker_trim`).
    extra: Arc<std::sync::OnceLock<(Vec<f32>, Option<f32>)>>,
}

impl GateJob {
    fn spawn(
        gate: &SpeakerGate,
        kind: GateJobKind,
        samples: Vec<i16>,
        len_at_submit: usize,
        committed_at_submit: usize,
        voiced_at_submit: usize,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let embedder = Arc::clone(&gate.embedder);
        let voiceprint = Arc::clone(&gate.voiceprint);
        let threshold = gate.threshold;
        let device = gate.device.clone();
        let audio_started_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs_f64(
                samples.len() as f64 / 16_000.0,
            ))
            .unwrap_or_else(std::time::Instant::now);
        let scored_len = samples.len();
        let extra = Arc::new(std::sync::OnceLock::new());
        let extra_w = Arc::clone(&extra);
        std::thread::spawn(move || {
            let local = SpeakerGate {
                embedder,
                voiceprint,
                threshold,
                device,
            };
            let scored = speaker_gate_embed_score(&local, &samples);
            let score = scored.map(|(score, e)| {
                let cohort = crate::always::speaker_trim::cohort_similarity(&e);
                let _ = extra_w.set((e, cohort));
                score
            });
            let _ = tx.send(score);
        });
        Self {
            kind,
            rx,
            len_at_submit,
            committed_at_submit,
            voiced_at_submit,
            audio_started_at,
            scored_len,
            extra,
        }
    }

    /// Similarity of the scored audio to the recent-impostor cohort
    /// (`None`: no cohort, or no embedding).
    fn cohort(&self) -> Option<f32> {
        self.extra.get().and_then(|(_, c)| *c)
    }

    fn embedding(&self) -> Option<&Vec<f32>> {
        self.extra.get().map(|(e, _)| e)
    }

    /// The timeline entry for a landed WINDOW verdict.
    fn window_verdict(&self, score: f32) -> crate::always::speaker_trim::WindowVerdict {
        crate::always::speaker_trim::WindowVerdict {
            start: self.len_at_submit - self.scored_len,
            end: self.len_at_submit,
            score,
            cohort: self.cohort(),
        }
    }

    /// The scored audio straddles a bypass→engaged echo-canceller edge.
    fn straddles_aec_engage(&self) -> bool {
        gate_audio_straddles_aec_engage(
            self.audio_started_at,
            std::time::Instant::now(),
            crate::always::audio::aec_output_engaged_at(),
        )
    }

    /// `Some(verdict)` once the score landed; `None` while in flight.
    /// A dead worker (panic) reads as an unverifiable score.
    fn poll(&self) -> Option<Option<f32>> {
        match self.rx.try_recv() {
            Ok(score) => Some(score),
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
        }
    }

    /// Block for the verdict (post-loop only), bounded.
    fn wait(&self, timeout: std::time::Duration) -> Option<Option<f32>> {
        match self.rx.recv_timeout(timeout) {
            Ok(score) => Some(score),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Some(None),
        }
    }

    /// The buffer this verdict describes no longer exists (chunk flush,
    /// tail truncation) — discard rather than apply it to other audio.
    fn is_stale(&self, speech_len: usize, committed: usize) -> bool {
        committed != self.committed_at_submit || speech_len < self.len_at_submit
    }
}

/// Whole-utterance scoring input: the most recent
/// `SPEAKER_GATE_WHOLE_MAX_SAMPLES` so a long media run can't make the
/// decisive embed arbitrarily slow.
fn speaker_gate_whole_window(samples: &[i16]) -> &[i16] {
    &samples[samples.len() - samples.len().min(SPEAKER_GATE_WHOLE_MAX_SAMPLES)..]
}

/// Cap for whole-utterance (decisive / tentative / final) scoring: 6 s.
const SPEAKER_GATE_WHOLE_MAX_SAMPLES: usize = 6 * 16_000;

/// Bound on how long the post-loop final check waits for a verdict that
/// is already in flight before it scores synchronously instead.
const SPEAKER_GATE_FINAL_WAIT_MS: u64 = 1_000;

/// Best cosine similarity between `embedding` and the enrolled profile,
/// taken over the combined voiceprint AND each individual enrollment
/// style. Returns the score plus which target won, for the logs.
///
/// Enrollment records three deliberately different styles (normal,
/// lower, louder) and stores each embedding, but the combined
/// voiceprint is their normalised sum — a centroid that is not equal to
/// any of them. Scoring against the centroid alone therefore caps what
/// the user can ever reach: measured on a real profile, a flawless
/// re-recording of the "louder" style tops out at 0.87, and the styles
/// sit as far as 0.66 from each other. Every genuine utterance paid
/// that gap, which pushed the first (shortest, noisiest) check below
/// threshold and delayed the listening overlay by whole seconds while
/// the ladder retried.
///
/// Taking the max costs one dot product per style over 256 floats and
/// never scores BELOW the old behaviour, since the centroid stays in
/// the candidate set.
fn best_voiceprint_match(
    embedding: &[f32],
    profile: &crate::always::voiceprint::VoiceProfile,
) -> (f32, &'static str) {
    use crate::always::speaker_embed::cosine;
    let mut best = cosine(embedding, &profile.voiceprint);
    let mut matched = "combined";
    for (step, step_embedding) in &profile.steps {
        // A profile written by a different model is rejected before the
        // gate is built, but a truncated/partial step would still be a
        // dimension mismatch — skip rather than score garbage.
        if step_embedding.len() != embedding.len() {
            continue;
        }
        let score = cosine(embedding, step_embedding);
        if score > best {
            best = score;
            matched = match step.as_str() {
                "normal" => "normal",
                "lower" => "lower",
                "louder" => "louder",
                _ => "step",
            };
        }
    }
    (best, matched)
}

/// Voiced audio needed before the mid-recording (early) speaker check
/// fires: 2 s of actual voice gives the embedding enough evidence
/// while still cutting a movie scene off ~2 s in.
const SPEAKER_GATE_EARLY_SAMPLES: usize = 32_000;

/// Consecutive failing unverified checks required before the early gate
/// drops an utterance. 4 × 0.25 s cadence ≈ 1 s of CONTINUOUSLY
/// non-user audio. One polluted window (a YouTube exclamation on top of
/// the user's speech) is nowhere near enough — the old single-window
/// drop destroyed the user's own utterance mid-sentence under exactly
/// that noise. Any passing window verifies the user instead, so a
/// streak only builds when NOTHING has ever matched.
const SPEAKER_GATE_REJECT_STREAK: usize = 4;

/// How long `StreamSession::finish` waits for SFSpeechRecognizer to
/// report its final result after end-of-utterance. The recognizer has
/// been consuming audio since speech onset, so finalization is usually
/// near-instant; 1.5s is a generous ceiling after which the best
/// partial is used instead of re-transcribing from scratch.
const APPLE_STREAM_FINISH_MS: u32 = 1500;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::always::{apple_stt, stt_apple};

/// Stand-ins for Apple's speech engine where it does not exist (Linux).
/// `StreamSession` is uninhabited: the capture pipeline's Apple-only
/// branches type-check here but can never run, and macOS is untouched.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod apple_stt {
    pub enum StreamSession {}
    impl StreamSession {
        pub fn start(_lang: Option<&str>, _phrases: &[String]) -> Option<Self> {
            None
        }
        pub fn feed(&mut self, _samples: &[i16]) {
            match *self {}
        }
        pub fn finish_with_outcome(
            self,
            _timeout_ms: u32,
        ) -> (Option<String>, crate::stt::LiveStreamOutcome) {
            match self {}
        }
    }
    // The pipeline drops a session explicitly; mirror the real type's Drop.
    impl Drop for StreamSession {
        fn drop(&mut self) {
            match *self {}
        }
    }
    pub fn check_availability() -> bool {
        false
    }
}
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod stt_apple {
    pub fn context_phrases() -> Vec<String> {
        Vec::new()
    }
}

/// Speaker-aware end-of-utterance. Generic VAD keeps the utterance open
/// as long as ANY speech-like audio continues — background media held
/// recordings hostage until the user paused the video (observed live:
/// dictation only pasted after pausing YouTube). Once the user's voice is
/// verified, the trailing window is re-scored every
/// `SPEAKER_TAIL_CHECK_EVERY_SAMPLES` of new voiced audio; after
/// `SPEAKER_TAIL_FAIL_STREAK` consecutive mismatches the utterance is cut
/// at the last matching boundary and finalized — so the end of dictation
/// is defined by THE USER going quiet, not by the room going quiet.
const SPEAKER_TAIL_CHECK_EVERY_SAMPLES: usize = 8_000; // 0.5s of voice
/// Re-check cadence while the speaker is still UNVERIFIED: 0.25 s of new
/// voiced audio between attempts. Tighter than the tail cadence — each
/// embed costs ~30-50 ms and the payoff is the listening overlay (and
/// live preview, which is gated on verification) appearing up to ~1 s
/// sooner. Reverts to `SPEAKER_TAIL_CHECK_EVERY_SAMPLES` once verified.
const SPEAKER_GATE_UNVERIFIED_CHECK_EVERY_SAMPLES: usize = 4_000; // 0.25s of voice
/// Trailing window scored by each tail check: 1.5s is enough voice for a
/// stable embedding while keeping the cut ~1.5s behind the user's last
/// word.
const SPEAKER_TAIL_WINDOW_SAMPLES: usize = 24_000;
/// FLOOR on consecutive mismatching windows before the cut. The actual
/// requirement scales with the user's configured `silence_secs` (see
/// `speaker_tail_fail_checks` in the record loop) so the pause tolerance
/// they chose applies to media-covered pauses too — a fixed 2-check
/// (~1s) cut felt "immediate" against a 2.2s configured window.
const SPEAKER_TAIL_FAIL_STREAK: usize = 2;
/// Tail windows are short and often carry media bleed UNDER the user's
/// live voice, so they score far noisier than full utterances — a mixed
/// user+media window can dip well below the gate threshold while the
/// user is genuinely still talking (observed live: mid-sentence cuts
/// with a video playing). Judge tails against a heavily relaxed
/// fraction: 0.6 × the default 0.50 = 0.30, still ~6× the measured
/// media-only tail score (~0.05 through real speakers).
const SPEAKER_TAIL_THRESHOLD_FACTOR: f32 = 0.6;

pub fn record_utterance(
    cfg: &AlwaysConfig,
    log: &mut Logger,
    transcriber: &Arc<dyn Transcriber>,
    rt: &tokio::runtime::Handle,
) -> Result<RecordResult> {
    record_with_local_vad(cfg, log, transcriber, rt)
}

/// No-op stub: wake-on-voice requires the cpal audio path.
#[cfg(not(feature = "cpal"))]
pub fn poll_speech_energy(_cfg: &AlwaysConfig) -> Result<bool> {
    Ok(false)
}

/// Single-frame energy probe used while idle-paused so the user can wake
/// listening by speaking without manually lifting pause.
///
/// Uses the cpal audio path on all platforms (via `audio::get_or_spawn()`).
/// Peeks at the newest frame from the ring buffer without consuming it,
/// so subsequent `record_utterance` calls are not affected.
#[cfg(feature = "cpal")]
pub fn poll_speech_energy(cfg: &AlwaysConfig) -> Result<bool> {
    let energy =
        newest_frame_energy()?.ok_or_else(|| anyhow::anyhow!("No audio frame available"))?;
    Ok(energy >= voice_activity_energy_threshold(cfg))
}

/// No-op stub: reading the input level requires the cpal audio path.
#[cfg(not(feature = "cpal"))]
pub fn newest_frame_energy() -> Result<Option<f64>> {
    Ok(None)
}

/// Energy of the newest captured frame, or `None` before the first one.
#[cfg(feature = "cpal")]
pub fn newest_frame_energy() -> Result<Option<f64>> {
    let source_arc = audio::get_or_spawn()?;
    // Peeking at the newest frame: this probe runs while capture is gated
    // and nobody consumes the recorder's queue, so the oldest queued frame
    // can be many seconds old. The question is whether the user is speaking now.
    let guard = source_arc.lock();
    let rec = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Audio recorder not available"))?;
    let Some(frame_buf) = rec.peek_newest_frame() else {
        return Ok(None);
    };
    let mut sample_buf = [0i16; FRAME_SAMPLES];
    let chunks = frame_buf.as_chunks::<2>();
    for (i, chunk) in chunks.0.iter().enumerate() {
        sample_buf[i] = i16::from_le_bytes([chunk[0], chunk[1]]);
    }
    Ok(Some(normalized_energy(&sample_buf[..])))
}

/// Speech shorter than this is treated as a "short utterance" and gets
/// the aggressive silence cutoff below. Tuned tight — only TRULY tiny
/// single-word commands ("yes", "no", "done", "stop", "next") should
/// trip the fast path. Earlier values (600ms) let normal opener phrases
/// like "So, ..." or "And, ..." into the short bucket and got cut off
/// mid-thought.
const SHORT_SPEECH_MS: u32 = 400;
/// Whether the utterance so far is shorter than [`SHORT_SPEECH_MS`] and
/// so gets the aggressive [`SHORT_SILENCE_MS`] cut. Measured over the
/// WHOLE utterance: audio already committed to chunks plus the live
/// buffer (16 samples per ms at 16 kHz).
///
/// Measuring the live buffer alone was a bug: right after a chunk flush
/// the live buffer holds one frame, so the next silent frame looked like
/// a brand-new 30 ms utterance, switched to the 7-frame short window
/// with ~9 silent frames already counted, and cut. Every utterance
/// longer than the chunk target (6 s) ended at its first ~270 ms pause
/// instead of the configured silence window, and was pasted in pieces.
fn is_short_utterance_so_far(committed_samples: usize, live_samples: usize) -> bool {
    ((committed_samples + live_samples) as u64 / 16) < SHORT_SPEECH_MS as u64
}
/// Silence-after-speech window for short utterances. Standard window
/// is `cfg.silence_secs`; for a short utterance we cut at 200ms so
/// single words ("yes", "ok") paste extremely fast.
/// Mid-sentence safety is covered by the higher-level `silence_secs` which
/// catches longer phrases once the utterance grows beyond `SHORT_SPEECH_MS`.
const SHORT_SILENCE_MS: u32 = 200;
/// Safety floor only. The configured `silence_secs` is validated once in
/// config (`SILENCE_SECS_MIN..=SILENCE_SECS_MAX`) and trusted here. The
/// old `NORMAL_SILENCE_CAP_SECS = 0.50` silently overrode every user
/// setting above half a second — combined with config's old 0.7 floor it
/// pinned the window to exactly 0.5s and made mid-speech cutoffs
/// untunable. Responsiveness is preserved by speculative STT, which
/// kicks off at 1/3 of the window regardless of its length.
const NORMAL_SILENCE_FLOOR_SECS: f64 = 0.30;
/// Lowered 0.70 → 0.60 for a snappier overlay: the user perceived the
/// activity-only overlay as slow to appear. Misfires are cheap — the
/// false-start retraction below (150ms window) pulls the announcement
/// back before any transcription work starts.
const EARLY_VOICE_ENERGY_RATIO: f64 = 0.60;
const EARLY_VOICE_FALSE_START_MS: u32 = 150;
/// Consecutive qualifying frames required before the early-voice
/// announcement fires. A single 30ms frame was enough before, and
/// keyboard clacks / door thumps / mouse clicks are near-always exactly
/// one frame of combined energy+Silero spike — they tripped the overlay
/// on noise that never became speech. Real speech onset sustains both
/// gates across frames, so requiring 2 (60ms total) kills transient
/// false positives at an imperceptible latency cost.
const EARLY_VOICE_MIN_FRAMES: usize = 2;
/// Keep-alive cadence for `VoiceActivityDetected` re-emits while an
/// utterance is live. The GUI arms a stale-overlay watchdog (6s lease)
/// on every detected event; the heartbeat keeps the lease fresh during
/// long utterances so a lost terminal event can never strand the
/// "Listening" overlay for more than one lease window.
const VOICE_HEARTBEAT_MS: u64 = 2000;
/// One-shot overlay warning when continuous speech reaches this many
/// seconds, so the hard cap never surprises anyone mid-thought. 25 min —
/// chunking transcribes as it goes, so only the absolute cap remains.
const LONG_RECORDING_WARN_SECS: u32 = 1500;
/// Continuous-speech hard cap (mirrors `max_speech_frames` below).
/// 30 minutes: an absolute runaway-recording safety only. Chunking (see
/// `chunker.rs`) removes the old 5-minute single-request cliff — audio is
/// flushed to STT every CHUNK_TARGET_SECS at a natural pause, so nothing
/// accumulates toward an API payload limit.
const MAX_SPEECH_SECS: u32 = 1800;
/// Flush the live buffer as a committed chunk at the next tentative
/// silence once it holds at least this much speech. This is deliberately
/// short: Groq's API is file-based, so "live" transcription means keeping
/// small committed chunks in flight while the user keeps talking, then
/// pasting once after the final relaxed pause.
const CHUNK_TARGET_SECS: u32 = 6;

/// `CHUNK_TARGET_SECS` with a test override: `ALWAYS_CHUNK_TARGET_SECS`
/// lets an end-to-end test exercise the chunk path with seconds of audio
/// instead of minutes. Floor of 3s so a typo can't flush every frame.
fn chunk_target_secs() -> u32 {
    std::env::var("ALWAYS_CHUNK_TARGET_SECS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|v| v.max(3))
        .unwrap_or(CHUNK_TARGET_SECS)
}
/// Absolute per-chunk ceiling: flush at a frame boundary even mid-speech
/// if the user talks continuously for this long without a tentative dip.
/// This keeps uninterrupted monologues from becoming one large final STT
/// call; natural-silence chunking above handles the common case.
const CHUNK_HARD_MAX_SECS: u32 = 15;
/// How far back from the hard-flush ceiling to look for the quietest
/// inter-word gap to cut at (see `chunker::quiet_cut_point`). Chunks cut
/// this way are 12–15 s; the remainder rides into the next chunk.
const HARD_FLUSH_SEARCH_SECS: u32 = 3;
/// Voiced (VAD speech-frame) audio in the open buffer after the last chunk
/// flush that makes the chunked tail worth transcribing even when its RMS
/// is under `energy_threshold` (see `chunked_tail_has_voice`). 0.3 s: a
/// single short word, well above an isolated noise frame.
const CHUNKED_TAIL_MIN_VOICED_SAMPLES: usize = 4_800;

/// Whether the open buffer after the last chunk flush holds speech worth
/// transcribing. The energy gate alone was tuned for whole utterances; for
/// a chunked tail it measured RMS over the tail INCLUDING the trailing
/// final-silence window, so a quiet mic's last sentence fell under 0.012
/// and was discarded as "pure trailing silence" — 2026-10-14 14:51:09Z:
/// the tail "Disappoint me when I get back." was recognised by the
/// speculative pass (twice) yet never pasted; the dictation ended
/// "…do everything. Um, uh, don't." The VAD already classified those
/// frames as speech, so either signal is enough.
fn chunked_tail_has_voice(energy: f64, threshold: f64, tail_voiced_samples: usize) -> bool {
    energy >= threshold || tail_voiced_samples >= CHUNKED_TAIL_MIN_VOICED_SAMPLES
}
/// First-speculation cadence, used in EVERY mode (not just consume mode):
/// fire the speculative transcription at a brief inter-phrase pause (~240ms
/// = 8 × 30ms frames) so a stream consumer sees text land as the user
/// speaks / can react to a leading wake word, instead of waiting for the
/// slower normal tentative mark. Only the PREVIEW (`TranscriptChunk`) timing
/// is affected — the final cut still uses the full silence window, so
/// dictation-finalization/paste latency is unchanged.
const CONSUME_STREAM_TENTATIVE_FRAMES: usize = 8;
/// Consume-mode LIVE streaming: while the user is talking continuously (no
/// pause to trigger the tentative-silence speculation above), re-transcribe
/// the growing buffer this often so previews land mid-sentence. Groq calls
/// are file-based (~0.7-1.5s each) and `speculation_pending` serialises them,
/// so this interval is measured from kickoff and the effective cadence
/// self-limits to ≈ one Groq round-trip. Kept well below that latency so a
/// new preview fires the instant the previous one lands — i.e. as fast as
/// Groq can answer. Only active in consume mode.
const CONSUME_STREAM_INTERVAL_MS: u64 = 200;
/// Minimum voiced audio before the first live preview fires (~0.25s), so even
/// a short utterance streams at least one preview before the final.
const CONSUME_STREAM_MIN_SAMPLES: usize = 4_000;
/// Cap each live preview to the last ~10s of audio. The preview re-transcribes
/// on the SAME single STT engine as the final; letting it grow unbounded meant
/// a long chunk's preview held the engine for seconds and stalled the final
/// transcription (a major source of consume-mode/Iris latency). 10s shows the
/// recent words while keeping every preview cheap; the final is always complete.
const CONSUME_STREAM_PREVIEW_MAX_SAMPLES: usize = 10 * 16_000;
/// Live mid-speech preview cadence for NON-streaming backends (Groq)
/// during normal dictation, gated by the `stt_live_preview` pref. Each
/// tick is a full cloud round trip (~250-400ms typical, up to ~1.5s),
/// so this is an order of magnitude slower than
/// `CONSUME_STREAM_INTERVAL_MS` above: fast enough that the overlay
/// text feels live, slow enough that a minute of dictation costs tens
/// of extra API calls, not hundreds.
const LIVE_PREVIEW_INTERVAL_MS: u64 = 1_500;
/// Live preview cadence for a LOCAL streaming engine (Nemotron).
///
/// `CONSUME_STREAM_INTERVAL_MS` above is 200ms and explicitly relies on a
/// Groq round trip to self-limit the rate ("the effective cadence
/// self-limits to ≈ one Groq round-trip"). A local engine has NO network
/// latency, so nothing throttles it: previews run back-to-back, each
/// re-decoding up to `CONSUME_STREAM_PREVIEW_MAX_SAMPLES` (10s) through the
/// model on this machine's own cores, continuously, for as long as the user
/// keeps talking. Observed effect: load average >90 and the recorder starved
/// of CPU (`rec_coreaudio_overrun`).
///
/// 700ms is above Nemotron's 560ms chunk period, so a preview still lands
/// roughly per chunk and the overlay stays live, while the engine gets real
/// idle time between passes.
const LOCAL_STREAM_INTERVAL_MS: u64 = 700;
/// Minimum NEW voiced audio before another local-streaming preview fires.
/// The 200ms path sets this to 0, so it re-decodes IDENTICAL audio when the
/// user pauses mid-sentence — pure waste on a compute-bound engine. 0.5s.
const LOCAL_STREAM_MIN_NEW_SAMPLES: usize = 8_000;
/// Minimum NEW voiced audio (samples at 16kHz, ~1s) accumulated since
/// the last live-preview kickoff before the next tick may fire.
/// Re-transcribing near-identical audio is a wasted round trip.
const LIVE_PREVIEW_MIN_NEW_SAMPLES: usize = 16_000;
/// Adaptive mid-sentence extension: when the speculative transcript ends
/// mid-thought (no terminator, or a trailing connector word), the final
/// silence window is stretched by this factor so a thinking pause doesn't
/// split one sentence into two pastes.
const MIDSENTENCE_EXTENSION_FACTOR: f64 = 2.0;
/// Absolute ceiling on the extra quiet the extension may add, so a large
/// user-configured window doesn't double into something absurd.
const MIDSENTENCE_MAX_EXTRA_SECS: f64 = 1.5;
/// Decision grace past the base silence window while the speculative STT
/// result is still in flight. The paste can't happen before STT completes
/// anyway (the post-loop wait blocks on the same result), so holding the
/// cut for up to this many frames costs ~zero user-visible latency — it
/// just moves the wait INSIDE the loop where the mid-sentence decision
/// can still extend the window. 20 frames = 600ms: observed Groq
/// kickoff→result times range ~0.7-1.0s, so 300ms of grace lost the race
/// whenever Groq was on the slow side of that band.
const MIDSENTENCE_DECISION_GRACE_FRAMES: usize = 20;
/// Trailing words that mark a clause as clearly unfinished even when
/// Whisper appended its habitual period. Lowercase, punctuation-stripped.
const TRAILING_CONNECTORS: &[&str] = &[
    "and", "but", "or", "so", "because", "which", "that", "to", "the", "a", "an", "with", "for",
    "of", "in", "on", "at", "by",
];

/// How the mid-speech live-preview loop ticks for the current
/// mode/engine/pref combination. `None` = no live preview at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreviewCadence {
    /// Minimum time between preview kickoffs.
    interval_ms: u64,
    /// New samples (beyond the last kickoff) required before the next
    /// tick. Zero for the fast local/consume path.
    min_new_samples: usize,
    /// Whether a pending tentative-silence speculation blocks the tick.
    /// The slow cloud path must never race the speculative/final
    /// transcription; the fast path never waited and must not start.
    require_speculation_idle: bool,
    /// Whether kicking off a preview flips the overlay to Transcribing.
    /// Consume/streaming previews historically did; the slow cloud
    /// preview keeps the Listening badge — the user is still talking
    /// and the partial text renders under it.
    flip_overlay: bool,
    /// Prefix the settled chunk-join text so a long chunked utterance's
    /// preview shows the whole sentence, not just the open chunk. Only
    /// the slow overlay path — consume-mode payloads are parsed by
    /// external consumers and must not change shape.
    prefix_settled_chunks: bool,
}

/// Decide whether — and how — the live preview loop is armed.
///
/// Priority: consume mode or a genuinely-streaming engine keep the
/// original fast cadence (unchanged behavior). Otherwise the
/// `stt_live_preview` pref arms a slow cloud cadence so Groq dictation
/// still shows provisional text while the user talks.
fn preview_cadence(
    consume_mode: bool,
    streaming_engine: bool,
    local_engine: bool,
    apple_engine: bool,
    live_preview_pref: bool,
) -> Option<PreviewCadence> {
    // Apple STT is non-streaming and file-based. Live preview competes with
    // final chunk transcription for the same serialized recognizer, adding
    // latency and empty-result races. Disable preview entirely for Apple.
    if apple_engine {
        return None;
    }
    // A LOCAL streaming engine is compute-bound, not network-bound. It must
    // be throttled explicitly — see `LOCAL_STREAM_INTERVAL_MS`. Checked
    // BEFORE the consume/streaming branch so a local streaming engine never
    // falls into the unthrottled cloud cadence, in consume mode or out of it.
    if streaming_engine && local_engine {
        return Some(PreviewCadence {
            interval_ms: LOCAL_STREAM_INTERVAL_MS,
            min_new_samples: LOCAL_STREAM_MIN_NEW_SAMPLES,
            require_speculation_idle: true,
            flip_overlay: true,
            prefix_settled_chunks: false,
        });
    }
    if consume_mode || streaming_engine {
        return Some(PreviewCadence {
            interval_ms: CONSUME_STREAM_INTERVAL_MS,
            min_new_samples: 0,
            require_speculation_idle: false,
            flip_overlay: true,
            prefix_settled_chunks: false,
        });
    }
    if live_preview_pref {
        return Some(PreviewCadence {
            interval_ms: LIVE_PREVIEW_INTERVAL_MS,
            min_new_samples: LIVE_PREVIEW_MIN_NEW_SAMPLES,
            require_speculation_idle: true,
            flip_overlay: false,
            prefix_settled_chunks: true,
        });
    }
    None
}

/// Live typing wants words on screen within about a second of being said:
/// local engines (≈10× real time on a laptop CPU) preview at least this
/// often while it is on. Cloud cadences are left alone (API round trips).
const LIVE_TYPING_INTERVAL_MS: u64 = 350;
const LIVE_TYPING_MIN_NEW_SAMPLES: usize = 2_400;
/// Fastest live-typing cadence. A word is typed once two previews agree,
/// so the cadence is most of the delay between saying a word and seeing it.
const LIVE_TYPING_MIN_INTERVAL_MS: u64 = 150;

/// Live-typing preview interval for a local engine: twice the last pass's
/// cost, so previews use at most half the time, between
/// `LIVE_TYPING_MIN_INTERVAL_MS` and the cadence's own interval. A cheap
/// engine (Parakeet: ~60-300 ms a pass) previews faster; a costly one keeps
/// the fixed cadence. `last_cost_ms` 0 = no pass yet: the fixed cadence.
fn live_typing_interval_ms(cadence_ms: u64, last_cost_ms: u64) -> u64 {
    if last_cost_ms == 0 {
        return cadence_ms;
    }
    last_cost_ms
        .saturating_mul(2)
        .clamp(LIVE_TYPING_MIN_INTERVAL_MS.min(cadence_ms), cadence_ms)
}

fn live_typing_cadence(
    mut c: PreviewCadence,
    live_typing: bool,
    local_engine: bool,
) -> PreviewCadence {
    if live_typing {
        // The typer needs committed chunks in front of the open speech.
        c.prefix_settled_chunks = true;
        if local_engine {
            c.interval_ms = c.interval_ms.min(LIVE_TYPING_INTERVAL_MS);
            c.min_new_samples = c.min_new_samples.min(LIVE_TYPING_MIN_NEW_SAMPLES);
        }
    }
    c
}

/// StateMonitor replaces its partial transcript on every event, so streaming
/// producers must send the cumulative text rather than the latest chunk only.
fn append_streaming_preview(accumulated: &mut String, chunk: &str) -> bool {
    let chunk = chunk.trim();
    if chunk.is_empty() {
        return false;
    }
    if !accumulated.is_empty() {
        accumulated.push(' ');
    }
    accumulated.push_str(chunk);
    true
}

/// Per-utterance live preview plumbing: the two-engine merger, the
/// Parakeet feed, and the voice-level meter. Dropping it ends all three:
/// the preview closes (no late text), Parakeet's utterance ends, and a
/// terminal zero level is sent.
#[derive(Default)]
struct UtterancePreview {
    preview: Option<Arc<crate::always::live_preview::LivePreview>>,
    parakeet: Option<crate::always::preview_asr::PreviewUtterance>,
    prebuffer_fed: bool,
    level: crate::always::level_meter::LiveLevel,
    /// Pre-onset audio for Parakeet only (longer than the 200 ms STT
    /// pre-buffer): see [`PREVIEW_PREROLL_FRAMES`].
    preroll: VecDeque<Vec<i16>>,
}

/// Pre-onset audio handed to Parakeet when the utterance opens (16 × 30 ms
/// = 480 ms). Parakeet EOU's first word needs leading context: measured
/// 2026-10-14 (5 TTS sentences, helper fed 3× slower than real time so
/// only the model decides), first-word emission after speech start with
/// 0 / 50 / 200 / 600 ms of leading room tone: 630–1420 (first words
/// dropped) / 370–510 / 260–600 / 280–590 ms. The shared 200 ms
/// pre-buffer ends at VAD confirmation, which lands 130–250 ms into the
/// speech (100 ms capture bursts), so Parakeet got −70…+50 ms of lead —
/// the slow regime. 480 ms keeps ≥ 200 ms of lead at the slowest onset;
/// the backlog costs ~6 helper steps (~27 ms each on the ANE), overlapped
/// with the wait for the first word's audio.
const PREVIEW_PREROLL_FRAMES: usize = 16;

impl UtterancePreview {
    /// Arm the preview for an Apple streaming session. Parakeet joins
    /// when the dictation language is English and the helper is warm.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    fn start(&mut self, session: &mut apple_stt::StreamSession, _lang: &str, _verified: bool) {
        match *session {}
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn start(&mut self, session: &mut apple_stt::StreamSession, lang: &str, verified: bool) {
        if self.preview.is_some() {
            return;
        }
        let preview = crate::always::live_preview::LivePreview::new(
            verified,
            crate::always::live_preview::LivePreview::broadcaster(),
        );
        session.set_partial_sink(Arc::clone(&preview));
        if crate::always::preview_asr::lang_is_english(lang)
            && let Some(asr) = crate::always::preview_asr::global()
        {
            let p = Arc::clone(&preview);
            self.parakeet = asr.begin(Arc::new(move |ev| {
                if let crate::always::preview_asr::PreviewEvent::Partial(text) = ev {
                    p.on_parakeet(&text);
                }
            }));
            if self.parakeet.is_none() {
                tracing::debug!("preview_asr_not_ready");
            }
        }
        self.preview = Some(preview);
    }

    /// Remember one pre-onset frame for Parakeet's pre-roll.
    fn preroll_push(&mut self, samples: &[i16]) {
        if self.preroll.len() >= PREVIEW_PREROLL_FRAMES {
            self.preroll.pop_front();
        }
        self.preroll.push_back(samples.to_vec());
    }

    /// Open Parakeet's utterance with its own pre-roll (falls back to the
    /// STT pre-buffer `samples` when none was collected).
    fn feed_prebuffer_once(&mut self, samples: &[i16]) {
        if self.prebuffer_fed {
            return;
        }
        self.prebuffer_fed = true;
        let preroll: Vec<i16> = self.preroll.drain(..).flatten().collect();
        if let Some(p) = self.parakeet.as_mut() {
            p.feed(if preroll.len() > samples.len() {
                &preroll
            } else {
                samples
            });
        }
    }

    /// One in-utterance frame (voiced, or a pause inside the utterance).
    /// The loudness meter only counts VOICED frames of a VERIFIED speaker
    /// (or My Voice off): it is the user's speaking-level meter, so room
    /// noise, pauses and not-yet-accepted media never move it.
    ///
    /// The overlay's dots are driven by this stream, so it is timed in
    /// capture time (`captured_at`) and a pause is announced once with a
    /// zero, unvoiced tick — see `level_meter::LiveLevel`.
    fn frame(
        &mut self,
        samples: &[i16],
        voiced: bool,
        verified: bool,
        captured_at: std::time::Instant,
    ) {
        use crate::always::level_meter::LevelEvent;
        if let Some(p) = self.parakeet.as_mut() {
            p.feed(samples);
        }
        if verified && let Some(preview) = &self.preview {
            preview.set_verified();
        }
        match self.level.frame(samples, voiced && verified, captured_at) {
            Some(LevelEvent::Level(energy, bands)) => {
                event::global_broadcaster().voice_level(energy, true, bands);
            }
            Some(LevelEvent::Rest) => {
                event::global_broadcaster().voice_level(0.0, false, [0.0; 5]);
            }
            None => {}
        }
    }
}

impl UtterancePreview {
    /// The live merged partial for the open speech (`None` before the
    /// preview started or when it is empty).
    fn open_text(&self) -> Option<String> {
        let text = self.preview.as_ref()?.open_text();
        (!text.trim().is_empty()).then_some(text)
    }

    /// Parakeet's text for the utterance when the Parakeet preview engine
    /// ran (`Some("")` = it ran and heard nothing), `None` when it did not.
    fn parakeet_snapshot(&self) -> Option<String> {
        match (&self.parakeet, &self.preview) {
            (Some(_), Some(preview)) => Some(preview.parakeet_text()),
            _ => None,
        }
    }
}

impl Drop for UtterancePreview {
    fn drop(&mut self) {
        if let Some(p) = &self.preview {
            p.close();
        }
        self.parakeet = None;
        if self.level.started() {
            event::global_broadcaster().voice_level(0.0, false, [0.0; 5]);
        }
    }
}

#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
fn record_with_local_vad(
    cfg: &AlwaysConfig,
    log: &mut Logger,
    transcriber: &Arc<dyn Transcriber>,
    rt: &tokio::runtime::Handle,
) -> Result<RecordResult> {
    let silence_frames = normal_silence_frames(cfg);
    // Live typing (opt-in): the session opens at voice onset; previews
    // carry its generation so they can only type into this utterance.
    let live_typing = crate::always::live_type::enabled(cfg.live_typing);
    let mut live_generation = 0u64;
    // Two distinct timeouts:
    // - `max_pre_voice_frames`: hard cap on the initial wait for voice
    //   onset. Uses `cfg.timeout_secs` (default 30s) so a stale recorder
    //   that never produces a voiced frame can't run forever.
    // - `max_speech_frames`: cap on continuous speech once voice is
    //   detected. 5 minutes is generous enough for long monologues
    //   (the original 30s cap was mid-sentence-cutting users who gave
    //   long prompts — observed split at the 28s mark).
    let max_pre_voice_frames = (cfg.timeout_secs as usize * 1000) / FRAME_MS as usize;
    let max_speech_frames = (MAX_SPEECH_SECS as usize * 1000) / FRAME_MS as usize;
    let min_speech_frames = (cfg.onset_ms / FRAME_MS).max(1) as usize;
    let voice_activity_energy_threshold = voice_activity_energy_threshold(cfg);
    let early_voice_energy_threshold =
        (voice_activity_energy_threshold * EARLY_VOICE_ENERGY_RATIO).max(cfg.hear_energy_threshold);
    let early_voice_false_start_frames =
        ((EARLY_VOICE_FALSE_START_MS as f64) / FRAME_MS as f64).ceil() as usize;
    // Short-utterance cutoff. Computed once; activated per-iteration
    // when `speech_samples` duration is still under SHORT_SPEECH_MS.
    let short_silence_frames = ((SHORT_SILENCE_MS as f64) / FRAME_MS as f64).ceil() as usize;
    // Two-stage end-of-utterance detection (Option B):
    // - At `eff_tentative_frames` (always the fast ~240ms cadence — see its
    //   computation below), kick off a SPECULATIVE transcription in a
    //   background thread using the audio captured so far.
    // - Continue recording until `silence_frames` (final).
    // - If speech resumes during the tentative window, discard the speculation.
    // - At final, if speculation is still valid (no resume), use its result —
    //   transcription has been running in parallel during the silence wait, so
    //   the user gets snappy paste with no extra latency cost.
    // Pre-buffer: keep 200ms of audio before speech detection to catch first words.
    // 50ms was too short — first syllable of "Run the program" was dropped. 200ms
    // gives enough headroom for VAD onset latency without bloating speech_samples.
    let pre_buffer_frames = (200 / FRAME_MS as usize).max(1);
    // Use persistent recorder to avoid process spawning overhead. Before the
    // model load below: a microphone that cannot open must not reload it per retry.
    let recorder_arc = audio::get_or_spawn()?;
    // Silero VAD via vad-rs. Frame size is locked to FRAME_SAMPLES (480 = 30ms @ 16kHz);
    // the wrapper enforces this and converts i16 → f32 internally.
    let vad = SileroVad::new().context("failed to load Silero VAD")?;
    let speech_threshold: f32 = cfg.silero_threshold;
    // Hysteresis: easier to STAY in speech than to ENTER it.
    // Silero's probability naturally dips below 0.5 during voiceless consonants
    // (h, s, f), inter-syllable pauses, and quiet syllables — without hysteresis,
    // these brief dips accumulate consecutive_silence and prematurely cut the
    // utterance mid-sentence. Reverted from 0.60 → 0.75 for snappier
    // end-of-speech: the previous 0.60 kept utterances alive through long
    // ambient/breath windows, making the daemon feel slow to start
    // transcribing. Mid-sentence "soft trailing" cases ('s', 'f', 'h')
    // are still covered by the smoothing window below.
    let silence_threshold: f32 = speech_threshold * 0.75;
    let mut last_prob: f32 = 0.0;
    // Probability smoothing window. Silero outputs per-512-sample (32ms) chunks;
    // single-frame dips during voiceless consonants (s/f/th/h) or breaths can
    // briefly drop prob below threshold without genuine end-of-utterance.
    // We track the last 10 readings (~300ms) and use the running max while in
    // speech — the prob must stay low for the FULL window to count as silence.
    // History: 8 frames cut mid-phrase; 16 still split soft trails; 24 was
    // safe but slow. Option-held pause is now the explicit long-break control,
    // so normal smoothing can stay tight without forcing every utterance to
    // wait behind a long tail.
    let smoothing_window: usize = 10;
    let mut prob_history: VecDeque<f32> = VecDeque::with_capacity(smoothing_window);

    let mut frame_buf = [0u8; FRAME_BYTES];
    // Pre-allocate ~4 seconds of audio (16000 Hz * 4s = 64000 samples) to avoid Vec growth
    let mut speech_samples: Vec<i16> = Vec::with_capacity(64_000);
    let mut consecutive_silence = 0usize;
    let mut consecutive_speech = 0usize;
    let mut tentative_voice_silence = 0usize;
    let mut in_speech = false;
    let mut voice_logged = false;
    let mut voice_activity_announced = false;
    let mut voice_activity_announced_at: Option<std::time::Instant> = None;
    let mut last_voice_heartbeat: Option<std::time::Instant> = None;
    // Capture time of the first frame of this utterance that looked like
    // speech — the reference point for the measured onset→badge latency
    // (speech time, not processing time: a frame can be processed well
    // after it was spoken if the loop fell behind). Declared before
    // `announce_voice_activity!` because macro_rules hygiene binds the
    // locals a macro reads at its DEFINITION site.
    let mut first_voice_at: Option<std::time::Instant> = None;
    // Capture time of the last frame that was voiced on its own evidence
    // (see where it is set). Measures how long after the voice really
    // stopped the loop first counts a silent frame.
    let mut last_loud_at: Option<std::time::Instant> = None;
    // Capture time of the frame being processed; its value when the loop
    // exits is the moment the final-silence cut was reached in speech time.
    let mut frame_captured_at = std::time::Instant::now();
    let mut early_voice_streak = 0usize;
    let mut long_recording_warned = false;
    let mut total_frames = 0usize;
    let mut pre_buffer: VecDeque<Vec<i16>> = VecDeque::with_capacity(pre_buffer_frames);

    // Single source of truth for the overlay state. Flips to Transcribing
    // at speculative STT kickoff (~60% of silence_secs), not on a early
    // energy dip — that mismatch made paste feel ~2s slower than the UI.
    // Final cut also guarantees the state. Resume mid-silence flips back.
    // (`allow(unused_assignments)` covers terminal flips before return.)
    let mut transcribing_overlay = false;
    // Helper: flip overlay to transcribing if not already.
    // The `#[allow(unused_assignments)]` covers terminal flips that
    // happen on the final iteration of the loop: the assignment is
    // observable by *subsequent* macro calls (which is exactly what
    // makes it correct), but on the last invocation before `return`
    // there's no subsequent reader, so the lint fires at the
    // expansion site. Scoping the allow into the macro body keeps
    // the surrounding code under the project-wide `-D warnings` gate.
    macro_rules! flip_to_transcribing {
        () => {{
            if !transcribing_overlay {
                #[allow(unused_assignments)]
                {
                    transcribing_overlay = true;
                }
                event::global_broadcaster().transcribing_started();
            }
        }};
    }
    macro_rules! flip_to_listening {
        () => {{
            if transcribing_overlay {
                #[allow(unused_assignments)]
                {
                    transcribing_overlay = false;
                }
                event::global_broadcaster().transcribing_stopped();
            }
        }};
    }
    macro_rules! announce_voice_activity {
        () => {{
            if !voice_activity_announced {
                voice_activity_announced = true;
                voice_activity_announced_at = Some(std::time::Instant::now());
                #[allow(unused_assignments)]
                {
                    last_voice_heartbeat = Some(std::time::Instant::now());
                }
                // Measured onset→badge latency. Previously only
                // derivable from constants, because `voice_detected` is
                // logged late (first frame past the energy check) and
                // understated the wait the user actually feels.
                tracing::info!(
                    latency_ms = first_voice_at.map(|t| t.elapsed().as_millis() as u64),
                    "listening_overlay_shown"
                );
                event::global_broadcaster().voice_activity_detected();
            }
        }};
    }

    // Optimization for very low energy thresholds (≤ 0.01): use fast energy check
    let use_fast_energy_check = cfg.energy_threshold <= 0.01;
    let fast_energy_threshold = voice_activity_energy_threshold;

    // For very low thresholds, we can use a simplified RMS calculation
    // that's much faster than the full normalized energy calculation
    let fast_energy_threshold_sq = if use_fast_energy_check {
        (fast_energy_threshold * 32768.0).powi(2) as i64
    } else {
        0
    };

    // Reusable per-frame sample buffer (stack allocated, no heap allocation per frame)
    let mut sample_buf = [0i16; FRAME_SAMPLES];

    // Speculation state (Option B): kicked off at tentative silence, may be
    // discarded if speech resumes before final silence.
    let speculation_slot = SpeculationSlot::new();
    let mut speculation_pending = false;
    // Speaker-trim plan the in-flight speculation's snapshot was cut with.
    let mut spec_trim = crate::always::speaker_trim::TrimPlan::default();
    // Live streaming preview: a lightweight PREVIEW stream that runs WHILE
    // the user is still speaking (the tentative speculation above only fires
    // at a pause). Armed by consume mode OR a genuinely-streaming active
    // engine — see the gating condition below. Independent of the
    // speculation slot / final path — it only re-transcribes the growing
    // buffer and emits a `TranscriptChunk`. The atomic serialises the
    // background transcribes (one round-trip at a time) and is cleared by
    // the thread on completion.
    let preview_pending = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    // Wall time of the last completed preview pass, for the live-typing
    // cadence (`live_typing_interval_ms`). 0 = none yet this session.
    let preview_cost_ms = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut last_preview_at: Option<std::time::Instant> = None;
    // Total voiced-buffer size (committed + live) at the last preview
    // kickoff. Drives the slow cloud cadence's "enough NEW audio" check
    // so a tick never re-transcribes near-identical audio.
    let mut samples_at_last_preview: usize = 0;
    // Adaptive mid-sentence extension: `decided` records that the text
    // deciding this silence run was inspected (either verdict) so the
    // decision grace stops holding the cut; reset on speech resume.
    let mut midsentence_decided = false;
    // The decided text verdict for this silence run (speculative STT, or
    // the chunk flushed at this pause) and whether a live partial already
    // ended on a hesitation ("uh", "and", "the", …). Both reset on speech
    // resume and on a chunk flush. See `final_silence_cut_frames`.
    let mut pause_text: Option<PauseText> = None;
    let mut partial_hesitating = false;
    let hesitation_frames = hesitation_silence_frames(cfg);
    // Rolling chunk transcription for long dictations (see chunker.rs).
    // `committed_samples` tracks audio already flushed out of the live
    // buffer so the long-recording warn/cap math still sees the total.
    // `voiced_since_flush` gates the speculation kickoff: after a chunk
    // drain the live buffer holds only trailing silence, which is not
    // worth a speculative STT round trip.
    let mut chunker = crate::always::chunker::ChunkAccumulator::new();
    let mut committed_samples = 0usize;
    let mut voiced_since_flush = true;
    // VAD-voiced samples in the open buffer since the last chunk flush —
    // decides whether a chunked tail is transcribed (see
    // `chunked_tail_has_voice`).
    let mut tail_voiced_samples = 0usize;
    // End of the last hard-cut chunk, fed as lead-in to the NEXT committed
    // chunk (never the tail) — see `chunker::SEAM_CONTEXT_SAMPLES`.
    let mut seam_context: Vec<i16> = Vec::new();

    // "My Voice" gate — resolved once per utterance, retried on a short
    // cadence until verified (first check at ~0.3s of voice, then every
    // 0.25s; decisive whole-utterance check at ~2s). A failing decisive
    // check returns DroppedSpeaker immediately, so
    // `speaker_checked == true` below always means "checked and passed
    // (or unverifiable → fail-open)".
    let speaker_gate_ctx = speaker_gate_ctx(cfg);
    // Mutable: when the gate is requested but the embedding engine is
    // unavailable, the utterance degrades to ungated (fail-open) instead of
    // dropping every spoken word — a verification outage must never make
    // the app deaf to its own user.
    let mut speaker_gate_requested = speaker_gate_ctx.requested;
    let speaker_gate = speaker_gate_ctx.gate;
    let mut speaker_checked = false;
    // Consecutive failing unverified trailing-window checks. The
    // decisive drop requires a SUSTAINED mismatch (see
    // SPEAKER_GATE_REJECT_STREAK), not one noisy window — a single
    // media-polluted window at the 2s mark used to destroy utterances
    // whose other windows passed.
    let mut gate_fail_streak = 0usize;
    // Actual voiced audio accumulated (excludes pre-buffer and the
    // trailing-silence frames that also land in `speech_samples`) —
    // the embedding needs real voice, not padded silence.
    let mut voiced_samples = 0usize;
    // Speaker verification ladder + tail monitor (see SPEAKER_TAIL_* /
    // SPEAKER_GATE_UNVERIFIED_* consts). The first check fires as soon as
    // the embedder has enough audio (MIN_EMBED_SAMPLES ≈ 0.3s voiced —
    // the pre-buffer is already in `speech_samples`, so the scored window
    // is really ~0.5s), then every 0.25s of new voice until verified.
    // After verification the cadence relaxes to 0.5s and watches the
    // trailing window so the utterance ends when the USER stops talking,
    // not when the room goes quiet.
    let mut next_speaker_check = crate::always::speaker_embed::MIN_EMBED_SAMPLES;
    let mut tail_fail_streak = 0usize;
    // Set when the mic-conflict watchdog fired mid-capture; turns the
    // finalized utterance into `PreemptedByMicConflict` so the caller
    // keeps the text but skips the paste.
    let mut mic_conflict_preempted = false;
    // The cut requires the user's voice to be absent from the trailing
    // windows for the user's own configured pause tolerance — one check
    // per 0.5s of voiced audio, so silence_secs = 2.2 → 5 checks.
    let speaker_tail_fail_checks =
        (((cfg.silence_secs * 16_000.0) / SPEAKER_TAIL_CHECK_EVERY_SAMPLES as f64).ceil() as usize)
            .max(SPEAKER_TAIL_FAIL_STREAK);
    // Live-buffer length at the last window that matched the user — a
    // tail cut truncates here so foreign trailing audio (movie line
    // after the user's last word) is never sent to STT.
    let mut confirmed_user_len = 0usize;
    // Segment-level view of this buffer: every full ladder window's
    // profile + recent-impostor scores, so foreign speech before the
    // user's first words / after his last ones is cut before STT (see
    // `speaker_trim`). `speaker_trimmed` = this utterance's audio was cut,
    // so the live stream (which heard everything) cannot supply its text.
    let mut speaker_timeline = crate::always::speaker_trim::Timeline::default();
    let mut speaker_trimmed = false;
    // At most one speaker check in flight, scored off this thread (see
    // `GateJob`). Its verdict is applied by `gate_apply_verdict!` on the
    // first frame after it lands — voiced or silent.
    let mut gate_job: Option<GateJob> = None;
    macro_rules! gate_apply_verdict {
        () => {{
            if let Some(score) = gate_job.as_ref().and_then(GateJob::poll) {
                let job = gate_job.take().expect("polled gate job present");
                if let Some(gate) = &speaker_gate
                    && !job.is_stale(speech_samples.len(), committed_samples)
                {
                    if job.kind == GateJobKind::Window
                        && job.scored_len >= crate::always::speaker_trim::WINDOW_SAMPLES
                        && let Some(s) = score
                    {
                        speaker_timeline.push(committed_samples, job.window_verdict(s));
                        // Endpoint on HIS voice: once the impostor just
                        // rejected (a phone reel) has talked for as many
                        // windows as the user's pause tolerance after his
                        // last words, the utterance ends there — the reel
                        // never reaches a chunk or the paste.
                        if speaker_checked && SPEAKER_GATE_ENFORCE_DROP {
                            let len = speech_samples.len();
                            let run = speaker_timeline.trailing_foreign(committed_samples, len);
                            if run >= speaker_tail_fail_checks.max(crate::always::speaker_trim::MIN_FOREIGN_RUN)
                                && let Some(cut) = speaker_timeline.plan(committed_samples, len).trail_from
                            {
                                tracing::info!(
                                    foreign_windows = run,
                                    kept_secs = cut as f64 / 16_000.0,
                                    trimmed_secs = (len - cut) as f64 / 16_000.0,
                                    "speaker_gate_trail_cut"
                                );
                                speech_samples.truncate(cut);
                                speaker_trimmed = true;
                                // Whatever was speculated included the reel.
                                speculation_pending = false;
                                speculation_slot.invalidate();
                                break;
                            }
                        }
                    }
                    // A borderline window pass that sounds more like the
                    // impostor just rejected (phone/TV voice the echo
                    // canceller cannot see) counts as a mismatch: the
                    // accumulated whole-utterance score decides instead.
                    let cohort_veto = !speaker_checked
                        && job.kind == GateJobKind::Window
                        && score.is_some_and(|s| {
                            s >= gate.threshold
                                && crate::always::speaker_trim::cohort_vetoes_pass(
                                    s,
                                    job.cohort(),
                                    gate.threshold,
                                )
                        });
                    if cohort_veto {
                        tracing::info!(
                            score = ?score,
                            cohort = ?job.cohort(),
                            "speaker_gate_cohort_veto"
                        );
                    }
                    if speaker_checked {
                        // VERIFIED phase: trailing-window tail monitor.
                        if job.kind == GateJobKind::Window {
                            let tail_threshold = gate.threshold * SPEAKER_TAIL_THRESHOLD_FACTOR;
                            if speaker_gate_allows_score(score, tail_threshold) {
                                tail_fail_streak = 0;
                                confirmed_user_len = job.len_at_submit;
                            } else {
                                tail_fail_streak += 1;
                                tracing::debug!(
                                    score = ?score,
                                    tail_threshold,
                                    streak = tail_fail_streak,
                                    "speaker_gate_tail_mismatch"
                                );
                                if SPEAKER_GATE_ENFORCE_DROP
                                    && tail_fail_streak >= speaker_tail_fail_checks
                                {
                                    tracing::info!(
                                        score = ?score,
                                        kept_secs = confirmed_user_len as f64 / 16_000.0,
                                        trimmed_secs = (speech_samples.len() - confirmed_user_len)
                                            as f64
                                            / 16_000.0,
                                        "speaker_gate_tail_cut"
                                    );
                                    speech_samples.truncate(confirmed_user_len);
                                    break;
                                }
                            }
                        }
                    } else if !cohort_veto && speaker_gate_allows_score(score, gate.threshold)
                        && job.kind == GateJobKind::Window
                        && job.straddles_aec_engage()
                    {
                        // Playback just started under this window and was
                        // not yet cancelled: no verdict either way; the
                        // next (cancelled) window decides.
                        tracing::info!(score = ?score, "speaker_gate_refused_aec_edge");
                    } else if !cohort_veto
                        && speaker_gate_allows_score(score, gate.threshold)
                        && !job.straddles_aec_engage()
                    {
                        let score = score.expect("accepted speaker score must be present");
                        speaker_checked = true;
                        confirmed_user_len = job.len_at_submit;
                        tail_fail_streak = 0;
                        tracing::info!(score, via = ?job.kind, "speaker_gate_verified");
                        // Foreign speech BEFORE the user's first words (a
                        // phone reel still talking when he started) never
                        // reaches STT: nothing is transcribed before
                        // verification, so the lead-in is dropped right
                        // here. Later windows cannot move this edge — it
                        // only depends on windows up to the first one that
                        // is not foreign.
                        let lead = speaker_timeline
                            .plan(committed_samples, speech_samples.len())
                            .lead
                            .min(job.len_at_submit.saturating_sub(job.scored_len));
                        if lead > 0 {
                            speech_samples.drain(..lead);
                            speaker_timeline.drain_front(lead);
                            confirmed_user_len = confirmed_user_len.saturating_sub(lead);
                            speaker_trimmed = true;
                            tracing::info!(
                                trimmed_secs = lead as f64 / 16_000.0,
                                kept_secs = speech_samples.len() as f64 / 16_000.0,
                                "speaker_gate_lead_trimmed"
                            );
                        }
                        announce_voice_activity!();
                        // The USER resumed speaking (verified) — the gated
                        // equivalent of the countdown cancel on voice onset.
                        if pause::countdown_active() {
                            pause::countdown_request_cancel();
                            tracing::info!("countdown_cancel_on_verified_voice");
                        }
                    } else {
                        match job.kind {
                            GateJobKind::Window => {
                                if job.voiced_at_submit
                                    >= speaker_gate_reject_from(MEDIA_PLAYING.load(Ordering::Relaxed))
                                {
                                    gate_fail_streak += 1;
                                    tracing::debug!(
                                        score = ?score,
                                        streak = gate_fail_streak,
                                        "speaker_gate_unverified_mismatch"
                                    );
                                    // Sustained window mismatch: let the
                                    // ACCUMULATED evidence (whole utterance)
                                    // decide. Previously the drop fired here
                                    // even when the whole-utterance score
                                    // passed — 20 own-voice utterances in
                                    // 3 days were dropped at 0.50–0.53
                                    // (logged as early_reject score).
                                    if SPEAKER_GATE_ENFORCE_DROP
                                        && gate_fail_streak >= SPEAKER_GATE_REJECT_STREAK
                                    {
                                        gate_job = Some(GateJob::spawn(
                                            gate,
                                            GateJobKind::Decisive,
                                            speaker_gate_whole_window(&speech_samples).to_vec(),
                                            speech_samples.len(),
                                            committed_samples,
                                            voiced_samples,
                                        ));
                                    }
                                }
                            }
                            GateJobKind::Decisive | GateJobKind::Tentative => {
                                if SPEAKER_GATE_ENFORCE_DROP {
                                    let score = score.unwrap_or(-1.0);
                                    if job.kind == GateJobKind::Decisive {
                                        tracing::info!(
                                            score,
                                            threshold = gate.threshold,
                                            streak = gate_fail_streak,
                                            "speaker_gate_early_reject"
                                        );
                                    } else {
                                        tracing::info!(
                                            score,
                                            threshold = gate.threshold,
                                            "speaker_gate_tentative_reject"
                                        );
                                    }
                                    speaker_gate_remember_foreign(job.embedding(), score);
                                    crate::always::rejected::stash_audio(&speech_samples, score);
                                    event::global_broadcaster().voice_activity_ended();
                                    flip_to_listening!();
                                    return Ok(RecordResult::DroppedSpeaker { score });
                                }
                            }
                        }
                    }
                }
            }
        }};
    }
    // Live streaming recognition session (Apple backend only). Created at
    // speech onset, fed every frame; partials broadcast as interim
    // transcripts and the final result replaces the end-of-utterance WAV
    // round trip. `None` on other backends or when the engine is
    // unavailable — everything below degrades to the existing paths.
    let mut stream_session: Option<apple_stt::StreamSession> = None;
    // Live preview (both engines push into it) + Parakeet feed + voice
    // level. Declared AFTER `stream_session` so it drops FIRST on every
    // exit path: the preview closes before the Apple session is freed.
    let mut utt_preview = UtterancePreview::default();
    let stream_session_lang = if cfg.lang == "auto" || cfg.lang.is_empty() {
        None
    } else {
        Some(cfg.lang.as_str())
    };

    loop {
        // A queued "My Voice" enrollment recording needs the mic and the
        // event-loop thread — abandon this capture cycle immediately so
        // the Settings UI's record button responds now, not after a
        // 30s pre-voice timeout. Anything already buffered is discarded
        // (the user just clicked "record my voice"; they are not mid-
        // dictation).
        if crate::always::enrollment::is_pending() {
            event::global_broadcaster().voice_activity_ended();
            flip_to_listening!();
            return Ok(RecordResult::Silence);
        }
        // Another app grabbed the microphone (the mic-conflict watchdog
        // polls every 1s). Stop capturing THIS instant rather than at the
        // top of the next event-loop iteration: `record_utterance` blocks
        // for up to `timeout_secs` waiting for voice, so the loop-level
        // gate in `event_loop` cannot see the flag until the wait ends —
        // which is how the user ended up with the same sentence
        // transcribed twice, once by each app.
        //
        // Only the mic-conflict source aborts mid-capture. The other
        // pause sources deliberately keep running here: `event_loop`
        // calls `process_one` WHILE audio-output-paused for its
        // wake-on-voice path, and aborting on `should_gate_capture()`
        // would cancel exactly the utterance that path exists to record.
        //
        // `break` (not an early return) so whatever was already spoken
        // still flows through the normal transcribe path below — the
        // words are kept and reported, just never pasted.
        if pause::is_mic_conflict_paused() {
            tracing::info!(voiced_samples, "capture_preempted_by_mic_conflict");
            mic_conflict_preempted = true;
            break;
        }
        // INVARIANT (concurrency): `read_frame` waits for the recorder's
        // reader thread to queue the next frame (up to one 30 ms frame
        // normally, READ_FRAME_TIMEOUT_MS at most) while holding
        // GLOBAL_RECORDER. `record_utterance` and `poll_speech_energy`
        // therefore MUST NOT run concurrently on different threads — they
        // would serialize on this lock and consume each other's frames.
        // The live pipeline upholds this by driving both from the single
        // event-loop thread; the reader thread only fills the queue.
        let read = {
            let mut recorder = recorder_arc.lock();
            let Some(ref mut rec) = *recorder else {
                return Err(anyhow::anyhow!("Audio recorder not available"));
            };
            let read = rec.read_frame(&mut frame_buf);
            if let Some(at) = rec.last_captured_at() {
                frame_captured_at = at;
            }
            match read {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    // Closed the ring so the capture thread stops.
                    // Respawn a fresh source on the next cycle.
                    if recorder.take().is_some() {
                        tracing::warn!("rec_timeout_recorder_reset");
                    }
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        };

        if read == 0 {
            // True EOF: the audio device disconnected, permissions revoked,
            // or the recorder exited. The danger is the dead source lingering
            // in the global slot — until the next `get_or_spawn` it returns
            // immediate EOF. Evict it now so the next cycle respawns fresh.
            {
                let mut recorder = recorder_arc.lock();
                if recorder.take().is_some() {
                    tracing::warn!("rec_eof_recorder_reset");
                }
            }
            break;
        }

        if read < FRAME_BYTES {
            // Partial frame (0 < read < FRAME_BYTES) at shutdown/disconnect:
            // preserve the existing behavior of ending the utterance. The
            // recorder is not necessarily dead here (a short read can precede
            // a clean EOF on the next iteration), so we do not evict it.
            break;
        }

        let chunks = frame_buf.as_chunks::<2>();
        for (i, chunk) in chunks.0.iter().enumerate() {
            sample_buf[i] = i16::from_le_bytes([chunk[0], chunk[1]]);
        }
        let samples = &sample_buf[..];

        // One inference per 30ms frame. vad-rs requires exactly 480 samples
        // (which is what `samples` always is here — see FRAME_SAMPLES). A
        // transient inference error keeps the previous probability rather
        // than mistakenly resetting to 0 and dropping a live utterance.
        if let Ok(prob) = vad.predict(samples) {
            last_prob = prob;
            if prob_history.len() >= smoothing_window {
                prob_history.pop_front();
            }
            prob_history.push_back(last_prob);
        }
        // Smoothed probability for end-of-speech check: use the MAX of recent
        // window so a single-frame dip does not register as silence. Brief
        // consonant gaps (s/f/th/h, ~30-100ms) leave the window max above
        // silence_threshold, preventing premature cutoff.
        let smoothed_max = prob_history
            .iter()
            .copied()
            .fold(0.0f32, f32::max)
            .max(last_prob);
        // Hysteresis: while already in speech, exit only when BOTH Silero's
        // smoothed max AND raw energy say silence; while not yet in speech,
        // require the raw higher Silero threshold to enter (faster onset).
        //
        // The energy fallback is the load-bearing fix for mid-speech cuts:
        // Silero misfires on soft trailing syllables, accent-edge phonemes,
        // and quiet voiced segments — it drops its probability for hundreds
        // of milliseconds while the user is genuinely still talking. Pure
        // Silero+smoothing can't recover from this because the max stays low
        // for the full window. Anchoring on raw energy means: as long as the
        // microphone is picking up sound above the user's configured energy
        // floor, the utterance stays open regardless of Silero's opinion.
        let frame_energy = if use_fast_energy_check {
            fast_normalized_energy(samples)
        } else {
            normalized_energy(samples)
        };
        // Use 2.0x energy_threshold for the in-speech keepalive: 1.5x let
        // HVAC/keyboard spikes keep `consecutive_silence` from advancing,
        // stretching the post-speech wait. 2.0x is still below normal speech
        // RMS (~0.04-0.10) but above typical ambient (~0.003-0.010).
        let energy_above_threshold = frame_energy >= cfg.energy_threshold * 2.0;
        let is_speech = if in_speech {
            smoothed_max >= silence_threshold || energy_above_threshold
        } else {
            last_prob >= speech_threshold
                || (last_prob >= speech_threshold * 0.65
                    && frame_energy >= cfg.energy_threshold * 1.1)
        };
        // Early-voice announce: a per-frame gate plus a short streak.
        // The gate ratios (0.60 energy / 0.45 Silero) are deliberately
        // loose for snappiness; the streak is the transient
        // discriminator (see EARLY_VOICE_MIN_FRAMES) and the 150ms
        // retraction below covers anything that still slips through.
        //
        // Skipped entirely when the "My Voice" gate is active
        // (`speaker_gate_requested`): those users enabled the feature
        // precisely so that other people and background media do not
        // register, and an announce-before-verify makes the overlay blink
        // on every non-user voice for the 40ms-4s until the gate rejects
        // it. With the gate on, the announce comes from
        // `speaker_gate_verified` / whole-utterance pass below instead —
        // slightly later, but only ever for the enrolled user.
        if is_speech && first_voice_at.is_none() {
            first_voice_at = Some(frame_captured_at);
        }
        // Last frame that was voiced on its OWN evidence (raw Silero or
        // energy), not merely kept "in speech" by the smoothing window.
        // Reference point for `speech_quiet_edge` below.
        if is_speech && (last_prob >= silence_threshold || energy_above_threshold) {
            last_loud_at = Some(frame_captured_at);
        }
        if !in_speech && !voice_activity_announced && !speaker_gate_requested {
            if early_voice_frame_ok(
                frame_energy,
                last_prob,
                early_voice_energy_threshold,
                speech_threshold,
            ) {
                early_voice_streak += 1;
            } else {
                early_voice_streak = 0;
            }
            if early_voice_streak >= EARLY_VOICE_MIN_FRAMES {
                // Show the listening overlay IMMEDIATELY on voice onset.
                // Without a speaker gate there is nothing to verify against,
                // so waiting would only add 0.2-4.3s of dead time before the
                // mic icon appears (measured live) — the single biggest
                // "it's not fast" complaint. A frame streak that never
                // becomes speech still retracts the overlay via the
                // early-voice false-start path below.
                announce_voice_activity!();
                tentative_voice_silence = 0;
                early_voice_streak = 0;
            }
        }

        // Lease heartbeat: re-emit VoiceActivityDetected every 2s while
        // the announcement is live so the GUI watchdog never expires
        // mid-utterance (see VOICE_HEARTBEAT_MS).
        if voice_activity_announced
            && last_voice_heartbeat.is_some_and(|t| {
                t.elapsed() >= std::time::Duration::from_millis(VOICE_HEARTBEAT_MS)
            })
        {
            last_voice_heartbeat = Some(std::time::Instant::now());
            event::global_broadcaster().voice_activity_detected();
        }

        if is_speech {
            tentative_voice_silence = 0;
            // Mid-utterance "still thinking" pause: the user had already
            // gone quiet for a bit and then kept talking, so this pause
            // never reached the final cutoff. Logged (not just discarded)
            // so silence_secs can eventually be tuned from the user's own
            // observed pause lengths instead of a guess — see
            // `midsentence_decision` for the sibling signal (content-based
            // extension hit rate).
            if in_speech && consecutive_silence > 0 {
                tracing::info!(
                    pause_ms = consecutive_silence as u32 * FRAME_MS,
                    "speech_resumed_after_pause"
                );
            }
            // Speech resumed: discard any pending speculation (its audio snapshot
            // is now stale because more speech will be appended).
            if speculation_pending {
                speculation_pending = false;
                speculation_slot.invalidate();
                // Overlay was likely flipped by speculation kickoff.
                // User resumed — flip back. (No-op if already listening.)
                flip_to_listening!();
            }
            midsentence_decided = false;
            pause_text = None;
            partial_hesitating = false;
            consecutive_speech += 1;
            consecutive_silence = 0;
            if consecutive_speech >= min_speech_frames {
                in_speech = true;
                // Start live recognition the moment speech is confirmed —
                // partials flowing early is the whole point. Only the Apple
                // backend has a streaming engine wired up.
                if stream_session.is_none()
                    && matches!(
                        cfg.transcriber_backend,
                        crate::stt_dispatch::TranscriberBackendChoice::Apple
                    )
                    && apple_stt::check_availability()
                {
                    stream_session = apple_stt::StreamSession::start(
                        stream_session_lang,
                        &stt_apple::context_phrases(),
                    );
                    if stream_session.is_none() {
                        tracing::debug!("apple_stream_session_unavailable");
                    }
                    if let Some(session) = stream_session.as_mut() {
                        utt_preview.start(
                            session,
                            &cfg.lang,
                            !speaker_gate_requested || speaker_checked,
                        );
                    }
                }
                if !voice_logged {
                    // Fast energy check for very low thresholds to minimize latency
                    let passes_energy_check = if use_fast_energy_check {
                        fast_energy_check(samples, fast_energy_threshold_sq)
                    } else {
                        let current_energy = normalized_energy(samples);
                        current_energy >= voice_activity_energy_threshold
                    };

                    if passes_energy_check {
                        // How far behind real time this frame was processed.
                        // Near zero when capture flows; a regression to
                        // burst delivery shows up here first.
                        log.write(Event::VoiceDetected {
                            audio_delivery_lag_ms: frame_captured_at.elapsed().as_millis() as u64,
                        });
                        voice_logged = true;
                        if live_typing {
                            live_generation = crate::always::live_type::begin(cfg.localization);
                        }

                        // Warn if energy is barely above threshold (within 20% margin)
                        // Use the already-calculated frame_energy to avoid redundant computation
                        if frame_energy < cfg.energy_threshold * 1.2 {
                            event::global_broadcaster().low_microphone_volume_maybe(frame_energy);
                        }

                        // Send voice activity detected event. With the
                        // "My Voice" gate active the overlay waits for
                        // speaker verification instead (see the ladder
                        // below) — unverified audio must stay invisible.
                        if !speaker_gate_requested {
                            announce_voice_activity!();
                        }
                        // Clear the idle-auto-paused flag the moment we
                        // see voice. Upstream calls `mark_voice_seen()`
                        // unconditionally below (every confirmed speech
                        // frame), so we only need to drop the idle flag
                        // here — that's the one piece upstream didn't
                        // wire and that was leaving us stuck in idle-pause
                        // after the audio-output auto-resume path.
                        if pause::is_idle_auto_paused() {
                            pause::set_idle_auto_paused(false);
                            let (effective, changed) = pause::recompute_effective();
                            if changed && !effective {
                                event::global_broadcaster().idle_auto_resumed();
                                event::global_broadcaster().resumed();
                            }
                        }
                        // Cancel any in-flight auto-enter countdown — the
                        // user is clearly still speaking. The dictation
                        // buffer is intentionally NOT cleared (cancel
                        // path in auto_enter_countdown leaves it), so
                        // when this fresh utterance finalises the
                        // dictation-merge gate in `handle_speech` picks
                        // up the previous text and appends. Without this
                        // cancel, a Return would fire mid-sentence and
                        // split the user's utterance in two.
                        //
                        // "My Voice" active: this voice is UNVERIFIED —
                        // background media was cancelling every countdown
                        // here, so auto-enter never fired while a video
                        // played. The cancel instead happens at speaker
                        // verification (see the ladder below).
                        if !speaker_gate_requested && pause::countdown_active() {
                            pause::countdown_request_cancel();
                            tracing::info!("countdown_cancel_on_voice_resume");
                        }
                    }
                }
                // Anchor the idle-pause watchdog: refresh on EVERY confirmed
                // speech frame so a long continuous utterance (>idle threshold)
                // never trips a false idle-auto-pause. Earlier code called this
                // exactly once per utterance start, so a user speaking
                // continuously for >idle_pause_secs would get auto-paused
                // mid-sentence even though there was no real silence gap.
                pause::mark_voice_seen();
                // Prepend pre-buffer to capture audio before VAD triggered
                for buffered_samples in pre_buffer.drain(..) {
                    speech_samples.extend_from_slice(&buffered_samples);
                }
                // Parakeet gets the 200 ms pre-buffer too, so its first
                // inference runs on the leading audio and the first word
                // is neither cold nor clipped.
                // The Apple live session opens on this same frame: give it
                // the pre-buffer too — it used to start at the confirming
                // frame, ~200 ms into the first word, and its final (the
                // pasted text for unchunked utterances) could drop the
                // first word ("Playing a real video, by the way." → pasted
                // "Video by the way", 2026-10-14 11:25:06Z).
                if !utt_preview.prebuffer_fed
                    && let Some(session) = stream_session.as_mut()
                {
                    session.feed(&speech_samples);
                }
                utt_preview.feed_prebuffer_once(&speech_samples);
            }
            if in_speech {
                speech_samples.extend_from_slice(samples);
                voiced_since_flush = true;
                voiced_samples += samples.len();
                tail_voiced_samples += samples.len();
                // Live recognition: feed the frame and broadcast any new
                // partial. Interim text stays hidden until the speaker is
                // verified — a stranger's words must never reach the
                // overlay even as a preview.
                // Partials are PUSHED by both engines into `utt_preview`;
                // before verification they are shown dimmed only (never
                // routed to consumers) — see live_preview.rs.
                if let Some(session) = stream_session.as_mut() {
                    session.feed(samples);
                }
                utt_preview.frame(
                    samples,
                    true,
                    !speaker_gate_requested || speaker_checked,
                    frame_captured_at,
                );
                // Same anchor refresh for the case where we were already in
                // speech (consecutive_speech overflows min_speech_frames
                // immediately) — keep the watchdog clock pinned to "right
                // now" for as long as audio is genuinely voice.
                pause::mark_voice_seen();

                // A requested gate with an unavailable embedding engine
                // cannot verify anyone. Fail OPEN after a bounded amount of
                // voiced audio: degrade this utterance to ungated and keep
                // listening. Dropping here made the app deaf to its own
                // user whenever the embedder was down — the exact opposite
                // of "only me".
                if speaker_gate_requested
                    && speaker_gate.is_none()
                    && voiced_samples >= SPEAKER_GATE_EARLY_SAMPLES
                {
                    tracing::warn!(voiced_samples, "speaker_gate_unavailable_fail_open");
                    speaker_gate_requested = false;
                }

                // "My Voice" ladder: one check per 0.25s of NEW voiced
                // audio while unverified, 0.5s after verification — scored
                // OFF this thread (see `GateJob`), at most one in flight,
                // so the frame loop never stalls behind an embedding.
                //
                // UNVERIFIED phase: a trailing-window match at the full
                // threshold verifies the user and only then raises the
                // listening badge — non-user voices never flash it. From
                // `speaker_gate_reject_from` (2 s, 4.25 s while media
                // plays), CONSECUTIVE failing windows build a streak; at
                // SPEAKER_GATE_REJECT_STREAK the whole utterance is
                // re-scored and only a failing whole-utterance score drops
                // it — background media must not hold the recorder
                // hostage, but noisy windows must not destroy the user's
                // own speech either.
                //
                // VERIFIED phase: keep scoring the trailing window. The
                // generic VAD can never end the utterance while media
                // keeps "talking" (consecutive_silence never grows), so
                // a mismatch streak is the real end-of-dictation signal:
                // the user stopped, something else holds the mic. Cut at
                // the last matching boundary and finalize what they said.
                gate_apply_verdict!();
                if let Some(gate) = &speaker_gate
                    && gate_job.is_none()
                    && voiced_samples >= next_speaker_check
                {
                    next_speaker_check = voiced_samples
                        + if speaker_checked {
                            SPEAKER_TAIL_CHECK_EVERY_SAMPLES
                        } else {
                            SPEAKER_GATE_UNVERIFIED_CHECK_EVERY_SAMPLES
                        };
                    let tail_len = SPEAKER_TAIL_WINDOW_SAMPLES.min(speech_samples.len());
                    gate_job = Some(GateJob::spawn(
                        gate,
                        GateJobKind::Window,
                        speech_samples[speech_samples.len() - tail_len..].to_vec(),
                        speech_samples.len(),
                        committed_samples,
                        voiced_samples,
                    ));
                }

                // LIVE preview: while the user is mid-sentence (this is the
                // voiced branch — no pause needed), re-transcribe the growing
                // buffer on an interval and emit it as a preview. Three
                // independent reasons this can be armed (see
                // `preview_cadence` for the priority):
                // - `is_consume_mode()`: a stream consumer (e.g. Iris) opted
                //   in via `SetConsumeMode`, regardless of engine.
                // - `transcriber.supports_streaming()`: the active engine
                //   genuinely streams (local cache-aware decode, e.g.
                //   Nemotron/MoonshineStreaming — fast, no network round
                //   trip), so the HUD can show live text as SPEC.md §5
                //   promises without waiting for an external consumer to ask.
                // - `cfg.stt_live_preview` (default on): non-streaming cloud
                //   backends (Groq) get a SLOW cadence — one full round trip
                //   every ~1.5s, and only once ~1s of new audio accumulated —
                //   so normal dictation shows provisional text while the
                //   user is still talking without hammering the API.
                // Serialised by `preview_pending`; the slow path additionally
                // yields to a pending speculation so it can never starve the
                // tentative-silence/final transcription. Preview only — the
                // final still comes from the speculation/chunker path,
                // unchanged.
                if let Some(cadence) = preview_cadence(
                    crate::always::pause::is_consume_mode(),
                    transcriber.supports_streaming(),
                    cfg.transcriber_backend.is_local(),
                    cfg.transcriber_backend.is_apple(),
                    cfg.stt_live_preview,
                )
                .map(|c| live_typing_cadence(c, live_typing, cfg.transcriber_backend.is_local()))
                    && speaker_gate_allows_stt(speaker_gate_requested, speaker_checked)
                    && speech_samples.len() >= CONSUME_STREAM_MIN_SAMPLES
                    && committed_samples + speech_samples.len()
                        >= samples_at_last_preview + cadence.min_new_samples
                    && !(cadence.require_speculation_idle && speculation_pending)
                    && !preview_pending.load(std::sync::atomic::Ordering::Relaxed)
                    && last_preview_at.is_none_or(|t| {
                        let interval = if live_typing && cfg.transcriber_backend.is_local() {
                            live_typing_interval_ms(
                                cadence.interval_ms,
                                preview_cost_ms.load(std::sync::atomic::Ordering::Relaxed),
                            )
                        } else {
                            cadence.interval_ms
                        };
                        t.elapsed() >= std::time::Duration::from_millis(interval)
                    })
                {
                    last_preview_at = Some(std::time::Instant::now());
                    samples_at_last_preview = committed_samples + speech_samples.len();
                    preview_pending.store(true, std::sync::atomic::Ordering::Relaxed);
                    if cadence.flip_overlay {
                        flip_to_transcribing!();
                    }
                    // Cap to the last N seconds so a long chunk's preview stays
                    // cheap and can't monopolize the single STT engine ahead of
                    // the final transcription.
                    let preview_len = CONSUME_STREAM_PREVIEW_MAX_SAMPLES.min(speech_samples.len());
                    let audio_snapshot =
                        speech_samples[speech_samples.len() - preview_len..].to_vec();
                    // Slow overlay path only: prefix the committed chunk
                    // texts so a long chunked utterance previews as the
                    // whole sentence, not just the open chunk. Cheap
                    // (non-blocking; `None` while any chunk is in flight).
                    let settled_prefix = if cadence.prefix_settled_chunks && !chunker.is_empty() {
                        chunker.join_handle().current_join()
                    } else {
                        None
                    };
                    // Live typing needs the whole sentence: committed chunks
                    // + open speech. While a chunk is in flight that is
                    // unknown (`settled_prefix` None), so nothing is typed.
                    let live = live_typing.then_some((live_generation, !chunker.is_empty()));
                    // Streaming engines run this preview even with live
                    // transcript off (live typing reuses it); the overlay
                    // still gets no text then (SPEC §5).
                    let show_live_text =
                        cfg.stt_live_preview || crate::always::pause::is_consume_mode();
                    let transcriber_for_preview = Arc::clone(transcriber);
                    let rt_for_preview = rt.clone();
                    let flag = Arc::clone(&preview_pending);
                    let cost = Arc::clone(&preview_cost_ms);
                    std::thread::spawn(move || {
                        let preview_started = std::time::Instant::now();
                        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || -> Result<crate::stt::TranscriptionResult> {
                                let wav = audio::create_wav_bytes_i16_mono_16k(&audio_snapshot)?;
                                let mut stream = transcriber_for_preview.transcribe_streaming(wav);
                                let mut accumulated = String::new();
                                rt_for_preview.block_on(async {
                                    while let Some(item) = stream.next().await {
                                        let item = item.map_err(anyhow::Error::from)?;
                                        if append_streaming_preview(&mut accumulated, &item.text)
                                            && show_live_text
                                        {
                                            let display = match settled_prefix.as_deref() {
                                                Some(prefix) if !prefix.is_empty() => {
                                                    format!("{prefix} {accumulated}")
                                                }
                                                _ => accumulated.clone(),
                                            };
                                            event::global_broadcaster().transcript_chunk(display);
                                        }
                                    }
                                    Ok::<(), anyhow::Error>(())
                                })?;
                                Ok(crate::stt::TranscriptionResult {
                                    text: accumulated,
                                    ..Default::default()
                                })
                            },
                        ));
                        match outcome {
                            Ok(Ok(result)) => {
                                let preview_ms = preview_started.elapsed().as_millis() as u64;
                                cost.store(preview_ms, std::sync::atomic::Ordering::Relaxed);
                                tracing::info!(
                                    chars = result.text.len(),
                                    preview_ms,
                                    "live_preview_sent"
                                );
                                if let Some((generation, chunks_present)) = live
                                    && !(chunks_present && settled_prefix.is_none())
                                {
                                    crate::always::live_type::preview(
                                        generation,
                                        settled_prefix.as_deref(),
                                        &result.text,
                                    );
                                }
                            }
                            Ok(Err(error)) => {
                                tracing::warn!(error = ?error, "streaming_preview_failed")
                            }
                            Err(error) => {
                                tracing::warn!(error = ?error, "streaming_preview_failed")
                            }
                        }
                        flag.store(false, std::sync::atomic::Ordering::Relaxed);
                    });
                }

                // Per-chunk ceiling: a pause-free monologue never reaches
                // the tentative-silence flush point, so cut at a frame
                // boundary once the chunk is oversized.
                if speech_samples.len() >= CHUNK_HARD_MAX_SECS as usize * 16_000
                    && speaker_gate_allows_stt(speaker_gate_requested, speaker_checked)
                {
                    // Cut in the quietest 30 ms of the last few seconds
                    // (an inter-word gap), not at the ceiling sample — a
                    // mid-word cut split one word across two recognitions
                    // and lost it on both sides (see `quiet_cut_point`).
                    // Audio after the cut is carried into the next chunk.
                    let cut = crate::always::chunker::quiet_cut_point(
                        &speech_samples,
                        HARD_FLUSH_SEARCH_SECS as usize * 16_000,
                    );
                    let carry = speech_samples.split_off(cut);
                    tracing::info!(
                        chunk_secs = speech_samples.len() / 16_000,
                        carry_ms = carry.len() / 16,
                        "chunk_hard_flush"
                    );
                    committed_samples += speech_samples.len();
                    let grammar = if cfg.postprocess_available() {
                        cfg.post_processor.clone()
                    } else {
                        None
                    };
                    let head = std::mem::replace(&mut speech_samples, carry);
                    let context = std::mem::replace(
                        &mut seam_context,
                        head[head
                            .len()
                            .saturating_sub(crate::always::chunker::SEAM_CONTEXT_SAMPLES)..]
                            .to_vec(),
                    );
                    chunker.show_live_text =
                        cfg.stt_live_preview || crate::always::pause::is_consume_mode();
                    chunker.flush_with_context(context, head, transcriber, grammar, rt);
                    speculation_pending = false;
                    speculation_slot.invalidate();
                    // The carried audio is the start of the user's next
                    // word: the open buffer is voiced.
                    voiced_since_flush = !speech_samples.is_empty();
                    tail_voiced_samples = speech_samples.len();
                    // The tail monitor's boundary points into the drained
                    // buffer — rebase to the fresh one. The carry-over was
                    // part of the verified chunk, so a later tail cut must
                    // keep it.
                    confirmed_user_len = speech_samples.len();
                    tail_fail_streak = 0;
                    gate_fail_streak = 0;
                }
            } else {
                // Speech-like frame before the onset is confirmed: it is
                // the start of the first word. Keep it in the pre-buffer
                // like any other pre-onset frame — it used to be dropped,
                // so every utterance lost its first (min_speech_frames-1)
                // × 30 ms and Parakeet saw a 30 ms jump into the word
                // (measured on the replayed feed 2026-10-14).
                pre_buffer.push_back(samples.to_vec());
                utt_preview.preroll_push(samples);
                if pre_buffer.len() > pre_buffer_frames {
                    pre_buffer.pop_front();
                }
            }
        } else if in_speech {
            utt_preview.frame(
                samples,
                false,
                !speaker_gate_requested || speaker_checked,
                frame_captured_at,
            );
            if keyboard::is_option_held() {
                consecutive_silence = 0;
                consecutive_speech = 0;
                speech_samples.extend_from_slice(samples);
                pause::mark_voice_seen();
                continue;
            }
            consecutive_silence += 1;
            if consecutive_silence == 1 {
                // First counted silent frame of this pause. Speech time, not
                // processing time (both stamps are capture times), plus how
                // far behind the live audio this frame was handled.
                tracing::info!(
                    since_last_voiced_ms = last_loud_at
                        .map(|t| frame_captured_at.saturating_duration_since(t).as_millis() as u64),
                    processing_lag_ms = frame_captured_at.elapsed().as_millis() as u64,
                    "speech_quiet_edge"
                );
            }
            consecutive_speech = 0;
            speech_samples.extend_from_slice(samples);

            // Short-utterance fast path. While the utterance is still
            // under SHORT_SPEECH_MS, use the aggressive cutoff. If speech
            // resumes and the total grows past the threshold, we
            // automatically fall back to the standard window on the
            // next iteration. No state, no commitment.
            let is_short = is_short_utterance_so_far(committed_samples, speech_samples.len());
            let eff_silence_frames = if is_short {
                short_silence_frames
            } else {
                silence_frames
            };
            // Always fire the first speculative round at the fast (~240ms)
            // cadence, not just in consume mode. This only moves up WHEN the
            // background peek transcription kicks off (`transcript_chunk`
            // preview) — the actual final-silence cut below is unchanged, so
            // dictation's paste latency is unaffected. It exists because a
            // stream consumer (e.g. Iris's wake-word redirect) watches these
            // early previews to decide whether to intercept the utterance
            // BEFORE the final paste commits; waiting until the old
            // ~20% (normal) / ~50% (short-utterance) tentative mark left
            // too thin a margin for that round trip and made the redirect
            // race the paste — sometimes losing it even when the wake word
            // was spoken and transcribed correctly.
            let eff_tentative_frames =
                CONSUME_STREAM_TENTATIVE_FRAMES.min(eff_silence_frames.saturating_sub(1).max(1));

            // At tentative silence with a target-sized buffer, COMMIT the
            // chunk instead of speculating: flush it for background
            // transcription (never discarded — see chunker.rs) and keep
            // recording into a fresh buffer. The seam lands inside a
            // silence region at a frame boundary, so no word is split.
            if voice_logged
                && consecutive_silence >= eff_tentative_frames
                && speech_samples.len() >= chunk_target_secs() as usize * 16_000
                && speaker_gate_allows_stt(speaker_gate_requested, speaker_checked)
            {
                committed_samples += speech_samples.len();
                let grammar = if cfg.postprocess_available() {
                    cfg.post_processor.clone()
                } else {
                    None
                };
                chunker.show_live_text =
                    cfg.stt_live_preview || crate::always::pause::is_consume_mode();
                chunker.flush_with_context(
                    std::mem::take(&mut seam_context),
                    std::mem::take(&mut speech_samples),
                    transcriber,
                    grammar,
                    rt,
                );
                speculation_pending = false;
                speculation_slot.invalidate();
                midsentence_decided = false;
                voiced_since_flush = false;
                tail_voiced_samples = 0;
                pause_text = None;
                partial_hesitating = false;
                // The tail monitor's boundary points into the drained
                // buffer — rebase to the fresh (empty) one.
                confirmed_user_len = 0;
                tail_fail_streak = 0;
            }

            // "My Voice": verify the speaker BEFORE any speculative STT
            // can leak a stranger's words into the overlay preview. Any
            // ladder verdict that landed during this pause is applied
            // first; then, still unverified at a tentative pause, the
            // whole utterance is scored OFF this thread (`GateJob`) and
            // its verdict applied on a later frame — speculation simply
            // waits for `speaker_checked`. Utterances too short to embed
            // are re-checked at final.
            gate_apply_verdict!();
            if voice_logged
                && voiced_since_flush
                && !speculation_pending
                && consecutive_silence >= eff_tentative_frames
                && let Some(gate) = &speaker_gate
                && !speaker_checked
                && gate_job.is_none()
                && voiced_samples >= crate::always::speaker_embed::MIN_EMBED_SAMPLES
            {
                gate_job = Some(GateJob::spawn(
                    gate,
                    GateJobKind::Tentative,
                    speaker_gate_whole_window(&speech_samples).to_vec(),
                    speech_samples.len(),
                    committed_samples,
                    voiced_samples,
                ));
            }
            let speculation_speaker_ok =
                speaker_gate_allows_stt(speaker_gate_requested, speaker_checked);

            // At tentative silence, kick off speculative transcription in the
            // background so the result is ready (or nearly so) by the time we
            // hit final silence. If the user resumes, we discard it above.
            // Skipped after a chunk drain until real speech lands in the
            // fresh buffer — trailing silence isn't worth an STT round trip.
            if voice_logged
                && voiced_since_flush
                && !speculation_pending
                && speculation_speaker_ok
                && consecutive_silence >= eff_tentative_frames
            {
                speculation_pending = true;
                speculation_slot.invalidate();
                let captured_gen = speculation_slot.current_generation();
                // Overlay → Transcribing when speculative STT starts.
                flip_to_transcribing!();
                // Same edges the final paste will use (see
                // `speaker_trim`): foreign lead-in/tail never transcribed.
                spec_trim = speaker_timeline.plan(committed_samples, speech_samples.len());
                let audio_snapshot = spec_trim.applied(&speech_samples);
                let transcriber_for_spec = Arc::clone(transcriber);
                let slot = Arc::clone(&speculation_slot);
                // For the speculative grammar warm below: the post-processor
                // and runtime handle must be owned by the thread (the `cfg`
                // borrow can't cross it).
                let grammar_warm = if cfg.postprocess_available() {
                    cfg.post_processor.clone()
                } else {
                    None
                };
                let rt_for_warm = rt.clone();
                // For the warm's target text: a chunked utterance pastes
                // the JOIN of the committed chunks + this tail, so the
                // warm must key on that join, not the tail alone.
                let chunk_join = chunker.join_handle();
                // Live preview off → no live text at all (consume-mode
                // consumers still get it).
                let show_spec_preview =
                    cfg.stt_live_preview || crate::always::pause::is_consume_mode();
                std::thread::spawn(move || {
                    // Wrap in catch_unwind: a panic in transcribe_from_bytes
                    // (network, deserialization, etc.) used to poison
                    // std::sync::Mutex and stall the next utterance. With
                    // parking_lot the lock can't poison, but we still want
                    // the slot populated with an Err so the main loop sees
                    // the failure instead of timing out.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                        || -> Result<crate::stt::TranscriptionResult> {
                            let wav = audio::create_wav_bytes_i16_mono_16k(&audio_snapshot)?;
                            transcriber_for_spec
                                .transcribe_from_bytes(wav)
                                .map_err(anyhow::Error::from)
                        },
                    ))
                    .unwrap_or_else(|panic_payload| {
                        let msg = panic_payload
                            .downcast_ref::<&'static str>()
                            .copied()
                            .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("speculation thread panicked");
                        tracing::error!(panic = %msg, "speculation transcription panicked");
                        Err(anyhow::anyhow!("speculation transcription panicked: {msg}"))
                    });
                    // Emit the speculative text as a TranscriptChunk so the
                    // overlay can show a streaming preview while we wait for
                    // final silence. If the user keeps talking, the final
                    // transcription will supersede this.
                    if show_spec_preview
                        && let Ok(ref r) = outcome
                        && !r.text.is_empty()
                    {
                        event::global_broadcaster().transcript_chunk(r.text.clone());
                    }
                    let warm_text = match &outcome {
                        Ok(r) if !r.text.is_empty() => Some(r.text.clone()),
                        _ => None,
                    };
                    // Store the STT result FIRST — the paste path must never
                    // wait on the grammar warm.
                    slot.store_if_current(captured_gen, outcome);
                    // Speculative grammar warm: when this STT result survives
                    // to final silence (the common case), the paste path asks
                    // grammar for the exact same text — starting the LLM call
                    // now hides its ~600ms inside the remaining silence wait.
                    // The single-flight cell in PostProcessor dedupes if the
                    // paste path arrives while this is still in flight. If
                    // the user resumed speaking, the final text differs and
                    // this warm is a wasted-but-cached call.
                    //
                    // Chunked utterance: the paste key is over the chunk
                    // join + tail (see `finalize_chunked`), so warm THAT,
                    // with each chunk as finalize would take it right now
                    // (corrected if its correction landed, raw otherwise).
                    // `None` while a chunk is still in flight.
                    if let Some(text) = warm_text
                        && captured_gen == slot.current_generation()
                        && let Some(pp) = grammar_warm
                    {
                        let warm_target = if chunk_join.chunk_count() > 0 {
                            chunk_join.current_join().map(|joined| {
                                // Byte-identical to finalize_chunked's
                                // assembly: trimmed tail, single-space
                                // separator, joined-only when the tail is
                                // empty.
                                let tail = text.trim();
                                if joined.is_empty() {
                                    tail.to_string()
                                } else if tail.is_empty() {
                                    joined
                                } else {
                                    format!("{joined} {tail}")
                                }
                            })
                        } else {
                            Some(text)
                        };
                        // Build through the SAME request builder as the
                        // paste path — identical tiering, candidates, and
                        // session context mean an identical cache key, so
                        // the paste path's grammar call is a cache hit.
                        // Same skip conditions as the paste path: short
                        // utterances bypass grammar, oversized joins skip
                        // the blocking pass.
                        if let Some(target) = warm_target
                            && !crate::always::event_loop::is_short_utterance(&target)
                            && target.chars().count()
                                <= crate::always::event_loop::GRAMMAR_MAX_CHARS
                        {
                            let req =
                                crate::always::correction_request::build(&target, pp.can_correct());
                            rt_for_warm.spawn(async move {
                                let _ = pp.process_request(&req).await;
                            });
                        }
                    }
                });
            }

            // Adaptive mid-sentence extension: once the speculative
            // outcome lands, inspect the text (non-consuming; every 2nd
            // frame to keep the hot loop cheap) and stretch the final
            // window when it ends mid-thought. Decided at most once per
            // silence run; both flags reset on speech resume.
            let adaptive_active = cfg.adaptive_silence_enabled && !is_short && speculation_pending;
            // The pause a chunk was flushed in has no speculative STT of
            // its own (the flush replaced it), and used to end the
            // utterance at the bare base window with NO content check —
            // 2026-10-14: 40 of 50 such pauses ended a dictation mid-
            // thought ("…goes all the..." pasted and Entered while the user
            // was still speaking). Decide it from the flushed chunk's raw
            // text instead, exactly like the speculation path.
            let post_flush_pause = cfg.adaptive_silence_enabled
                && !is_short
                && !speculation_pending
                && !voiced_since_flush
                && committed_samples > 0;
            if (adaptive_active || post_flush_pause)
                && !midsentence_decided
                && consecutive_silence.is_multiple_of(2)
            {
                let decided_text = if adaptive_active {
                    speculation_slot
                        .peek_ready()
                        .then(|| speculation_slot.peek_text().unwrap_or_default())
                } else {
                    chunker.last_raw()
                };
                if let Some(text) = decided_text {
                    midsentence_decided = true;
                    let verdict = classify_pause_text(&cfg.localization, &text);
                    pause_text = Some(verdict);
                    // One line either way so production logs show how often
                    // the heuristic fires vs. passes.
                    tracing::info!(
                        extended = verdict != PauseText::Complete,
                        verdict = ?verdict,
                        source = if adaptive_active { "speculation" } else { "chunk" },
                        decided_at_frame = consecutive_silence,
                        base_frames = eff_silence_frames,
                        extended_frames = extended_silence_frames(silence_frames),
                        hesitation_frames,
                        "midsentence_decision"
                    );
                }
            }
            // A live partial ending on "uh" / "and" / "the" is heard before
            // any final text exists: hold the cut on it at once. Checked
            // every 4th silence frame (a lock + short string merge).
            if cfg.adaptive_silence_enabled
                && !is_short
                && !partial_hesitating
                && consecutive_silence >= eff_tentative_frames
                && consecutive_silence.is_multiple_of(4)
                && let Some(partial) = utt_preview.open_text()
                && partial_says_hesitating(&cfg.localization, &partial)
            {
                partial_hesitating = true;
                tracing::info!(
                    at_frame = consecutive_silence,
                    hesitation_frames,
                    "hesitation_hold_from_partial"
                );
            }

            let eff_final_frames = final_silence_cut_frames(
                eff_silence_frames,
                silence_frames,
                hesitation_frames,
                PauseVerdict {
                    text_pending: (adaptive_active || post_flush_pause) && !midsentence_decided,
                    text: pause_text,
                    partial_hesitating,
                },
            );
            if consecutive_silence >= eff_final_frames {
                break;
            }
        } else {
            consecutive_speech = 0;
            // A speech-like blip that died before anything was announced:
            // drop the latency reference with it. Left set, the next real
            // utterance in this same recording call would measure its
            // badge latency from the stale blip — the same class of bogus
            // multi-second `latency_ms` values as the retraction leak
            // fixed below.
            if !voice_activity_announced && early_voice_streak == 0 {
                first_voice_at = None;
            }
            if voice_activity_announced && !voice_logged {
                tentative_voice_silence += 1;
                let enough_wall_time = voice_activity_announced_at
                    .map(|started| {
                        started.elapsed()
                            >= std::time::Duration::from_millis(EARLY_VOICE_FALSE_START_MS as u64)
                    })
                    .unwrap_or(false);
                if enough_wall_time && tentative_voice_silence >= early_voice_false_start_frames {
                    voice_activity_announced = false;
                    voice_activity_announced_at = None;
                    // Reset the latency reference too. It is set once per
                    // speech-like frame and was never cleared, so after a
                    // retracted false start it kept measuring from the
                    // FIRST sound of the whole recording call rather than
                    // from the utterance actually being announced. That
                    // made `listening_overlay_shown.latency_ms` report
                    // multi-second values for badges that appeared in
                    // 13 ms — observed at 20467 ms — and sent a previous
                    // investigation chasing a latency problem that did
                    // not exist.
                    first_voice_at = None;
                    tentative_voice_silence = 0;
                    event::global_broadcaster().voice_activity_ended();
                }
            }
            // Maintain pre-buffer: add new frame, drop oldest if full
            pre_buffer.push_back(samples.to_vec());
            utt_preview.preroll_push(samples);
            if pre_buffer.len() > pre_buffer_frames {
                pre_buffer.pop_front();
            }
        }

        total_frames += 1;
        // One-shot heads-up well before the hard cap cuts the recording.
        // Includes chunk-committed audio — the live buffer resets per chunk.
        if in_speech && !long_recording_warned {
            let speech_secs = ((committed_samples + speech_samples.len()) / 16_000) as u32;
            if speech_secs >= LONG_RECORDING_WARN_SECS {
                long_recording_warned = true;
                tracing::info!(
                    speech_secs,
                    cap_secs = MAX_SPEECH_SECS,
                    "long_recording_warning"
                );
                event::global_broadcaster().long_recording_warning(speech_secs, MAX_SPEECH_SECS);
            }
        }
        // Two-tier timeout: pre-voice frames get the short cap so a
        // dead recorder bails fast; in-speech frames get the long cap
        // so a user mid-monologue doesn't get sliced in half.
        let effective_max = if in_speech {
            max_speech_frames
        } else {
            max_pre_voice_frames
        };
        if total_frames >= effective_max {
            break;
        }
    }

    // "Speech end" for latency accounting: the capture time of the frame
    // on which the final-silence cut fired — i.e. when the user's silence
    // window actually elapsed, not when the loop got around to it.
    let speech_end_at = frame_captured_at;
    // Capture is over: end the live preview + Parakeet feed and send the
    // terminal zero level now, not after transcription.
    let preview_text = utt_preview.parakeet_snapshot();
    drop(std::mem::take(&mut utt_preview));

    let has_chunks = !chunker.is_empty();

    if speech_samples.is_empty() && !has_chunks {
        // Send voice activity ended event if no speech was detected
        event::global_broadcaster().voice_activity_ended();
        // Don't set listening to false here - let it time out naturally
        // We bailed without ever entering speech, so only the pre-voice
        // cap matters here (speech cap can't have fired — `in_speech`
        // was never true).
        return if total_frames >= max_pre_voice_frames {
            Ok(RecordResult::Timeout)
        } else {
            Ok(RecordResult::Silence)
        };
    }

    // Final energy check using appropriate method based on threshold
    let speech_energy = if speech_samples.is_empty() {
        0.0
    } else if use_fast_energy_check {
        fast_normalized_energy(&speech_samples)
    } else {
        normalized_energy(&speech_samples)
    };

    // Only log drops if we actually logged voice detection. With committed
    // chunks in flight this gate applies to the TAIL only (it decides
    // whether the tail is worth transcribing) — a whisper-quiet ending
    // must never discard ten minutes of already-committed speech.
    let tail_has_voice = if has_chunks {
        chunked_tail_has_voice(speech_energy, cfg.energy_threshold, tail_voiced_samples)
    } else {
        speech_energy >= cfg.energy_threshold
    };
    if has_chunks && tail_has_voice && speech_energy < cfg.energy_threshold {
        tracing::info!(
            energy = speech_energy,
            tail_voiced_ms = tail_voiced_samples / 16,
            "chunked_tail_kept_by_vad"
        );
    }
    if !has_chunks && !tail_has_voice {
        event::global_broadcaster().voice_activity_ended();
        // Predictive overlay may have flipped to Transcribing during the
        // silence wait — there's no transcription coming on the dropped
        // path, so unflip so the badge doesn't lie.
        flip_to_listening!();
        // Don't set listening to false here - let it time out naturally
        if voice_logged {
            // Only log dropped energy if we previously logged voice detected
            return Ok(RecordResult::DroppedLowEnergy {
                energy: speech_energy,
            });
        } else {
            // Silent drop - we never logged voice detected, so just return silence
            return Ok(RecordResult::Silence);
        }
    }

    // "My Voice" final check: utterances that ended before the early
    // (~2s) or tentative checks could verify the speaker are checked
    // here, before any STT spend. Fail CLOSED: a snippet too short to
    // even embed (< 0.5s of voice) is dropped, not pasted — background
    // media constantly produces short bursts, and one stranger's
    // "Okay." landing in the user's editor breaks the entire promise
    // of the gate. (Observed live: a movie-voice tail transcribed as
    // "Okay." and pasted under the old fail-open rule.)
    if speaker_gate_requested && !speaker_checked {
        let threshold = speaker_gate
            .as_ref()
            .map_or(cfg.speaker_gate_threshold as f32, |gate| gate.threshold);
        // Accumulated evidence first: a verdict already in flight for
        // THIS buffer (normally the tentative-pause whole-utterance score,
        // submitted >= ~0.3 s before the final cut) is awaited instead of
        // re-embedding from scratch, so the paste does not wait on a
        // fresh model call. A passing window verdict also verifies. Only
        // when nothing usable is in flight is the utterance scored here.
        let landed = gate_job
            .take()
            .filter(|job| !job.is_stale(speech_samples.len(), committed_samples))
            .and_then(|job| {
                let waited = std::time::Instant::now();
                let verdict =
                    job.wait(std::time::Duration::from_millis(SPEAKER_GATE_FINAL_WAIT_MS));
                tracing::debug!(
                    kind = ?job.kind,
                    wait_ms = waited.elapsed().as_millis() as u64,
                    "speaker_gate_final_awaited"
                );
                verdict.map(|score| {
                    (
                        job.kind,
                        score,
                        job.audio_started_at,
                        job.embedding().cloned(),
                        job.cohort(),
                    )
                })
            });
        let whole_started_at = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs_f64(
                speaker_gate_whole_window(&speech_samples).len() as f64 / 16_000.0,
            ))
            .unwrap_or_else(std::time::Instant::now);
        // A landed window pass vetoed by the impostor cohort (see the
        // ladder) does not verify here either: the whole utterance decides.
        let landed = landed.filter(|(kind, score, _, _, cohort)| {
            !(*kind == GateJobKind::Window
                && score.is_some_and(|s| {
                    s >= threshold
                        && crate::always::speaker_trim::cohort_vetoes_pass(s, *cohort, threshold)
                }))
        });
        let (score, scored_from, scored_embedding) = match landed {
            Some((_, score, from, e, _)) if speaker_gate_allows_score(score, threshold) => {
                (score, from, e)
            }
            Some((GateJobKind::Tentative | GateJobKind::Decisive, score, from, e, _)) => {
                (score, from, e)
            }
            _ => {
                let scored = speaker_gate.as_ref().and_then(|gate| {
                    (voiced_samples >= crate::always::speaker_embed::MIN_EMBED_SAMPLES)
                        .then(|| {
                            speaker_gate_embed_score(
                                gate,
                                speaker_gate_whole_window(&speech_samples),
                            )
                        })
                        .flatten()
                });
                match scored {
                    Some((s, e)) => (Some(s), whole_started_at, Some(e)),
                    None => (None, whole_started_at, None),
                }
            }
        };
        // A pass on audio that straddles a playback-start edge is not
        // trusted (see `gate_audio_straddles_aec_engage`): the utterance
        // goes to the recoverable rejected list instead of being pasted.
        let aec_edge = speaker_gate_allows_score(score, threshold)
            && gate_audio_straddles_aec_engage(
                scored_from,
                std::time::Instant::now(),
                crate::always::audio::aec_output_engaged_at(),
            );
        if aec_edge {
            tracing::info!(score = ?score, "speaker_gate_refused_aec_edge_final");
        }
        if SPEAKER_GATE_ENFORCE_DROP
            && (aec_edge || !speaker_gate_allows_transcription(true, score, threshold))
        {
            if speaker_gate.is_none() {
                tracing::warn!("speaker_gate_unavailable_reject");
            } else if voiced_samples < crate::always::speaker_embed::MIN_EMBED_SAMPLES {
                tracing::info!(voiced_samples, "speaker_gate_dropped_unverifiable_short");
            } else {
                tracing::info!(score = ?score, threshold, "speaker_gate_final_reject");
            }
            if let Some(s) = score {
                speaker_gate_remember_foreign(scored_embedding.as_ref(), s);
            }
            crate::always::rejected::stash_audio(&speech_samples, score.unwrap_or(-1.0));
            event::global_broadcaster().voice_activity_ended();
            flip_to_listening!();
            return Ok(RecordResult::DroppedSpeaker {
                score: score.unwrap_or(-1.0),
            });
        }
    }
    // Segment-level "My Voice": the utterance is the user's, but foreign
    // speech around his words (a phone reel talking before he started /
    // after he stopped) is cut before STT — see `speaker_trim`. Nothing
    // is cut without a recent impostor on record, and every window that
    // is not clearly that impostor is kept whole.
    let final_trim = if speaker_gate_requested {
        speaker_timeline.plan(committed_samples, speech_samples.len())
    } else {
        crate::always::speaker_trim::TrimPlan::default()
    };
    if speaker_gate_requested && !speaker_timeline.is_empty() {
        tracing::info!(windows = %speaker_timeline.summary(), "speaker_gate_timeline");
    }
    if !final_trim.is_empty() {
        let (lead, trail) = final_trim.apply(&mut speech_samples);
        speaker_trimmed = true;
        tracing::info!(
            lead_secs = lead as f64 / 16_000.0,
            trail_secs = trail as f64 / 16_000.0,
            kept_secs = speech_samples.len() as f64 / 16_000.0,
            "speaker_gate_edges_trimmed"
        );
    }
    // The speculative pass transcribed the snapshot trimmed by the plan
    // known at kickoff; if a verdict landed since and moved an edge, its
    // text no longer matches the audio — transcribe afresh.
    if speculation_pending && final_trim != spec_trim {
        speculation_pending = false;
        speculation_slot.invalidate();
        tracing::info!("speculation_dropped_trim_changed");
    }
    // Accepted own-voice utterance: feed the adaptive pool (off-thread,
    // enrolled-only drift guard inside).
    if speaker_gate_requested && let Some(gate) = &speaker_gate {
        speaker_gate_admit_accepted(gate, &speech_samples, voiced_samples);
    }

    // Guarantee Transcribing overlay (speculation usually already flipped).
    flip_to_transcribing!();

    // Chunked utterance whose tail is pure trailing silence: nothing to
    // transcribe here — assemble the committed chunks directly.
    if has_chunks && !tail_has_voice {
        return finalize_chunked(
            &chunker,
            transcriber,
            String::new(),
            &crate::stt::TranscriptionResult::default(),
            false,
            committed_samples,
            speech_energy.max(cfg.energy_threshold),
            speech_end_at,
            false,
        )
        .map(|r| apply_mic_conflict_preemption(r, mic_conflict_preempted));
    }

    // Try to use the speculative transcription if it was kicked off and
    // wasn't invalidated by a speech resume. Wait if it's still in
    // flight — it has been running for up to (silence_secs - tentative)
    // seconds already, so it's likely complete or close to it. The wait
    // cap scales with utterance length: a flat 10s meant a 2-minute
    // monologue routinely timed out, threw the near-done speculative
    // result away, and re-transcribed the ENTIRE audio from scratch —
    // doubling the worst wait exactly when it was already longest.
    let speculation = if speculation_pending {
        let started_wait = std::time::Instant::now();
        let audio_secs = speech_samples.len() as f64 / 16_000.0;
        // Floor lowered 10s → 2s: a local re-transcribe costs ~300ms, so waiting
        // a full 10s for a stalled speculative result before falling back is
        // pure dead time. 2s is plenty for a healthy speculation to land.
        let max_wait = std::time::Duration::from_secs_f64((audio_secs * 0.5).clamp(2.0, 60.0));
        let mut taken: Option<Result<crate::stt::TranscriptionResult>> = None;
        let mut last_heartbeat = std::time::Instant::now();
        loop {
            if let Some(r) = speculation_slot.take() {
                taken = Some(r);
                break;
            }
            if started_wait.elapsed() >= max_wait {
                break;
            }
            // Keep the GUI's transcribing lease fresh during long waits
            // (TranscribingStarted re-emits double as the heartbeat).
            if last_heartbeat.elapsed() >= std::time::Duration::from_secs(2) {
                last_heartbeat = std::time::Instant::now();
                event::global_broadcaster().transcribing_started();
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        taken
    } else {
        None
    };

    // Speech-to-text finishing is NOT the end of "Transcribing" for the
    // HUD: grammar and paste still follow, and ending the state here
    // flipped the badge back to "Listening" for that stretch. The state
    // is closed by the utterance's terminal events in `event_loop`
    // (TranscriptFinal, a filter/drop, or `emit_utterance_terminal`).
    //
    // Consume the live session BEFORE considering speculation: the
    // recognizer ran while the user was speaking, so the final text is
    // typically already available — no speculation wait, no WAV round
    // trip. This is the path that takes end-of-utterance paste latency
    // from ~1s down to ~0-300ms. Empty result (no speech recognized)
    // falls through to the established paths.
    // A chunked utterance cannot use the streaming final as its tail. The
    // live session runs from speech onset across every chunk flush, but what
    // `finish` returns is not reliably either the whole utterance or just the
    // open tail — logs on 2026-10-13 showed it overlapping committed chunks
    // ("…when I was... When Iris I was not using Iris when I was…" and a
    // whole utterance pasted twice), because `finalize_chunked` appends it
    // after the chunk join. Drop it and let the tail be transcribed from
    // its own samples (speculation or a fresh pass) like before streaming.
    if has_chunks && let Some(session) = stream_session.take() {
        drop(session);
        tracing::info!("streaming_final_skipped_chunked");
    }
    // The live session heard the foreign audio the speaker trim removed:
    // its text would paste it back. Speculation / a fresh pass over the
    // trimmed buffer supplies the text instead.
    if speaker_trimmed && let Some(session) = stream_session.take() {
        drop(session);
        tracing::info!("streaming_final_skipped_speaker_trimmed");
    }
    let mut live_stream = crate::stt::LiveStreamOutcome::NotRun;
    let streaming_final = match stream_session.take() {
        Some(session) => {
            let (text, outcome) = session.finish_with_outcome(APPLE_STREAM_FINISH_MS);
            live_stream = outcome;
            match &text {
                Some(t) => {
                    tracing::info!(chars = t.chars().count(), "streaming_final_used");
                }
                None => {
                    tracing::info!(outcome = ?outcome, "streaming_final_empty");
                }
            }
            text.filter(|t| !t.trim().is_empty())
        }
        None => None,
    };
    // The speculative file pass (already finished or awaited above — no
    // extra wait) carries the engine's acoustic confidence for nearly the
    // same audio; keep it for the foreign-speech gate even when the
    // streaming final supplies the text.
    let speculation_confidence = speculation
        .as_ref()
        .and_then(|r| r.as_ref().ok())
        .and_then(|r| r.evidence.confidence);

    // Set when a chunked utterance's tail could not be transcribed at all.
    let mut tail_lost = false;
    let (mut result, speculation_used) = if let Some(text) = streaming_final {
        (
            crate::stt::TranscriptionResult {
                text,
                ..Default::default()
            },
            true,
        )
    } else {
        match speculation {
            Some(Ok(r)) => (r, true),
            // A chunked utterance whose tail holds no audio (the last cut
            // landed on its end): nothing is left to transcribe. Sending it
            // got HTTP 400 "audio_too_short" from Groq and flagged the
            // dictation as missing a part (2026-11-26 prod: 13 times).
            _ if has_chunks && speech_samples.len() < MIN_TAIL_SAMPLES => {
                tracing::info!(samples = speech_samples.len(), "chunked_tail_empty_skipped");
                (crate::stt::TranscriptionResult::default(), false)
            }
            _ => {
                // No speculation, speculation errored, or timeout — do a fresh
                // transcription with the full audio (including any trailing silence).
                let wav_data = match audio::create_wav_bytes_i16_mono_16k(&speech_samples) {
                    Ok(data) => data,
                    Err(err) => {
                        event::global_broadcaster().transcribing_stopped();
                        return Err(err).context("failed to create WAV data in memory");
                    }
                };
                // The blocking transcription below can run tens of seconds
                // for long audio — heartbeat from a helper thread so the
                // GUI's transcribing lease can't expire mid-call.
                //
                // CRITICAL LATENCY FIX: the heartbeat must poll the stop flag
                // frequently. The previous version slept a full `from_secs(2)`
                // as its FIRST action, so `join()` below blocked until that 2s
                // sleep expired even though local parakeet finishes in
                // ~100-300ms — injecting a flat ~2000ms tax on EVERY
                // non-speculative utterance (measured: a 33-char clip logged
                // stt_wait_ms=2005, identical to a 936-char one — proof it was
                // the timer, not compute). We keep the 2s heartbeat CADENCE but
                // tick the sleep in 50ms slices so `join()` returns within ~50ms
                // of transcription completing.
                let heartbeat_stop = Arc::new(AtomicBool::new(false));
                let heartbeat_handle = {
                    let stop = Arc::clone(&heartbeat_stop);
                    std::thread::spawn(move || {
                        const TICK: std::time::Duration = std::time::Duration::from_millis(50);
                        const BEAT_EVERY: std::time::Duration = std::time::Duration::from_secs(2);
                        let mut since_beat = std::time::Duration::ZERO;
                        while !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(TICK);
                            since_beat += TICK;
                            if since_beat >= BEAT_EVERY {
                                since_beat = std::time::Duration::ZERO;
                                if stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                event::global_broadcaster().transcribing_started();
                            }
                        }
                    })
                };
                // Chunked tail: a Parakeet rescue starts only if this call
                // runs abnormally long, so a recognizer timeout still has the
                // tail's words ready without adding wait (see `TailRescue`).
                let tail_rescue = has_chunks.then(|| TailRescue::arm(cfg, &speech_samples));
                let transcribed = transcriber.transcribe_from_bytes(wav_data);
                heartbeat_stop.store(true, Ordering::Relaxed);
                let _ = heartbeat_handle.join();
                match transcribed {
                    Ok(result) => {
                        if let Some(rescue) = tail_rescue {
                            rescue.cancel();
                        }
                        (result, false)
                    }
                    Err(err) if !has_chunks => {
                        event::global_broadcaster().transcribing_stopped();
                        return Err(err).context("failed to transcribe utterance");
                    }
                    // The tail of a chunked utterance failed: the committed
                    // chunks are already transcribed and must still be pasted.
                    Err(err) => {
                        // Parakeet rescue first (already decoding, bounded
                        // wait), then one fresh call to the pasting engine
                        // — the only recovery for a non-English Apple tail
                        // or the Parakeet V3 backend, where no rescue runs.
                        let text = recover_failed_chunked_tail(
                            &speech_samples,
                            &anyhow::Error::from(err),
                            chunker.chunk_count(),
                            |span| {
                                tail_rescue
                                    .and_then(TailRescue::finish)
                                    .filter(|t| !t.trim().is_empty())
                                    .or_else(|| retry_tail_once(transcriber, span))
                            },
                        );
                        tail_lost = text.is_none();
                        let text = text.unwrap_or_default();
                        (
                            crate::stt::TranscriptionResult {
                                text,
                                ..Default::default()
                            },
                            false,
                        )
                    }
                }
            }
        }
    };
    let stt_done_at = std::time::Instant::now();
    if result.evidence.confidence.is_none() {
        result.evidence.confidence = speculation_confidence;
    }
    result.evidence.live_stream = live_stream;
    result.evidence.preview_text = preview_text;

    let raw = result.text.clone();

    // Chunked utterance with a voiced tail: the noise filters below are
    // tuned to judge a whole short utterance and would here judge only
    // the tail — route to assembly instead.
    if has_chunks {
        return finalize_chunked(
            &chunker,
            transcriber,
            raw,
            &result,
            tail_lost,
            committed_samples + speech_samples.len(),
            speech_energy.max(cfg.energy_threshold),
            speech_end_at,
            speculation_used,
        )
        .map(|r| apply_mic_conflict_preemption(r, mic_conflict_preempted));
    }

    // Enhanced noise detection: filter out empty, very short, or low-energy results
    if raw.is_empty() {
        return Ok(RecordResult::DroppedNoise { raw });
    }

    // Filter very short results that are likely noise (less than 2 characters)
    let raw_trimmed = raw.trim();
    if raw_trimmed.len() < 2 {
        // Privacy: gate transcript text even for filtered noise
        if crate::always::telemetry::should_log_transcripts() {
            tracing::debug!(text = %raw, "dropped_noise_too_short");
        } else {
            tracing::debug!(chars = raw.chars().count(), "dropped_noise_too_short");
        }
        return Ok(RecordResult::DroppedNoise { raw });
    }

    // Filter results with very low energy - likely background noise
    if speech_energy < cfg.energy_threshold * 0.5 {
        tracing::debug!(
            energy = speech_energy,
            threshold = cfg.energy_threshold,
            "dropped_noise_low_energy"
        );
        return Ok(RecordResult::DroppedNoise { raw });
    }

    Ok(apply_mic_conflict_preemption(
        RecordResult::Speech {
            text: raw,
            energy: speech_energy,
            transcription: result,
            timing: UtteranceTiming {
                speech_end_at,
                stt_done_at,
                speculation_used,
            },
        },
        mic_conflict_preempted,
    ))
}

/// Turn a finalized utterance into [`RecordResult::PreemptedByMicConflict`]
/// when another app took the microphone mid-capture. The transcript is
/// carried through so the words are not lost, but the variant tells the
/// caller not to paste: the app that took the mic is about to paste its
/// own transcript of the very same speech.
///
/// Non-speech outcomes (silence, noise, a speaker-gate drop) pass
/// through unchanged — there is nothing to keep and nothing to suppress.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
fn apply_mic_conflict_preemption(result: RecordResult, preempted: bool) -> RecordResult {
    if !preempted {
        return result;
    }
    match result {
        RecordResult::Speech { text, .. } => RecordResult::PreemptedByMicConflict { text },
        other => other,
    }
}

/// Stub where the capture pipeline is not built (Windows; Linux without `cpal`).
#[cfg(not(any(target_os = "macos", all(target_os = "linux", feature = "cpal"))))]
fn record_with_local_vad(
    _cfg: &AlwaysConfig,
    _log: &mut Logger,
    _transcriber: &Arc<dyn Transcriber>,
    _rt: &tokio::runtime::Handle,
) -> Result<RecordResult> {
    Err(anyhow::anyhow!(
        "Audio capture not supported on this platform"
    ))
}

/// Text for the tail of a chunked utterance whose transcription failed
/// (2026-10-14T17:48:45Z: Apple STT timed out on a ~1 s tail and the
/// 480 already-transcribed characters of the three committed chunks were
/// discarded with it). The tail audio is saved to the failed-chunks
/// recovery dir first; `fallback` gets one try at the same span (the
/// Parakeet helper, then a fresh call to the pasting engine, in
/// production). Its text is returned when it heard words, otherwise
/// `None`: the tail is left out — never replaced by marker text, which
/// would be pasted (2026-10-16: a user got `[audio saved: chunk 2]` in his
/// message) — and the committed chunks are still assembled and pasted.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
fn recover_failed_chunked_tail(
    tail: &[i16],
    err: &anyhow::Error,
    committed_chunks: usize,
    fallback: impl FnOnce(&[i16]) -> Option<String>,
) -> Option<String> {
    let chunk_no = committed_chunks + 1;
    let saved = crate::always::chunker::spill_audio(tail, &format!("{chunk_no}-tail"));
    let recovered = fallback(tail)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    tracing::warn!(
        error = %format!("{err:#}"),
        committed_chunks,
        tail_secs = tail.len() as f64 / 16_000.0,
        saved = saved.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
        recovered = recovered.is_some(),
        recovered_chars = recovered.as_ref().map_or(0, |t| t.chars().count()),
        "chunked_tail_stt_failed"
    );
    recovered
}

/// Shortest chunked tail worth transcribing: 0.01 s at 16 kHz, Groq's
/// minimum audio length (shorter gets HTTP 400 `audio_too_short`).
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
const MIN_TAIL_SAMPLES: usize = 160;

/// One fresh transcription of a failed chunked tail by the pasting engine.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
fn retry_tail_once(transcriber: &Arc<dyn Transcriber>, span: &[i16]) -> Option<String> {
    let wav = audio::create_wav_bytes_i16_mono_16k(span).ok()?;
    match transcriber.transcribe_from_bytes(wav) {
        Ok(r) => {
            tracing::info!(
                chars = r.text.trim().chars().count(),
                "chunked_tail_retry_succeeded"
            );
            Some(r.text.trim().to_string()).filter(|t| !t.is_empty())
        }
        Err(err) => {
            tracing::warn!(error = %err, "chunked_tail_retry_failed");
            None
        }
    }
}

/// The pasting recognizer's tail pass normally returns well inside this
/// (fresh passes 2026-10-13/14: n=271, p99 2.8 s, max 3.5 s). Still
/// running past it means trouble (Apple times out at 12 s), so the
/// Parakeet rescue of the tail starts here, in parallel, and is usually
/// done before the recognizer gives up.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
const TAIL_RESCUE_ARM_MS: u64 = 4_000;
/// Extra wait for the rescue text once the recognizer has failed. Bounds
/// what a failure can add on top of the recognizer's own timeout.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
const TAIL_RESCUE_MAX_EXTRA_MS: u64 = 1_500;
/// Ceiling for the helper's own decode of one span (it runs off-thread;
/// the paste never waits on it longer than `TAIL_RESCUE_MAX_EXTRA_MS`).
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
const TAIL_RESCUE_DECODE_MS: u64 = 15_000;

/// Parakeet recovery of a chunked utterance's tail, armed alongside the
/// pasting recognizer's tail pass. Starts decoding only after
/// `TAIL_RESCUE_ARM_MS` (or at once when the recognizer fails sooner), so
/// the normal path never shares the Neural Engine with it; only where the
/// Parakeet helper already runs (Apple backend, English) and is warm.
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
struct TailRescue {
    go: std::sync::mpsc::Sender<bool>,
    text: std::sync::mpsc::Receiver<Option<String>>,
}

#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
impl TailRescue {
    fn arm(cfg: &AlwaysConfig, tail: &[i16]) -> Self {
        let (go, go_rx) = std::sync::mpsc::channel::<bool>();
        let (text_tx, text) = std::sync::mpsc::channel();
        let usable = cfg.transcriber_backend.is_apple()
            && crate::always::preview_asr::lang_is_english(&cfg.lang);
        let tail = usable.then(|| tail.to_vec());
        std::thread::spawn(move || {
            let Some(tail) = tail else {
                let _ = text_tx.send(None);
                return;
            };
            match go_rx.recv_timeout(std::time::Duration::from_millis(TAIL_RESCUE_ARM_MS)) {
                Ok(true) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Ok(false) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
            let started = std::time::Instant::now();
            let words = crate::always::preview_asr::global().and_then(|asr| {
                asr.transcribe_span(
                    &tail,
                    std::time::Duration::from_millis(TAIL_RESCUE_DECODE_MS),
                )
            });
            tracing::info!(
                tail_secs = tail.len() as f64 / 16_000.0,
                decode_ms = started.elapsed().as_millis() as u64,
                heard = words.as_ref().is_some_and(|w| !w.trim().is_empty()),
                "chunked_tail_rescue_decoded"
            );
            let _ = text_tx.send(words);
        });
        Self { go, text }
    }

    /// The recognizer succeeded: never start the rescue.
    fn cancel(self) {
        let _ = self.go.send(false);
    }

    /// The recognizer failed: start now if not yet started, and take the
    /// rescue's text if it lands within `TAIL_RESCUE_MAX_EXTRA_MS`.
    fn finish(self) -> Option<String> {
        let _ = self.go.send(true);
        self.text
            .recv_timeout(std::time::Duration::from_millis(TAIL_RESCUE_MAX_EXTRA_MS))
            .ok()
            .flatten()
    }
}

/// Error text when no part of a chunked dictation could be transcribed
/// (matched by `event_loop::classify_transcription_error`).
pub const CHUNKS_LOST_ERROR: &str = "dictation could not be transcribed, audio saved";

/// Assemble a chunked utterance: wait for committed chunks, join them in
/// flush order, and append the (already transcribed) tail text.
/// `tail_lost`: the tail's speech could not be transcribed (left out).
#[cfg(any(target_os = "macos", all(target_os = "linux", feature = "cpal")))]
#[allow(clippy::too_many_arguments)]
fn finalize_chunked(
    chunker: &crate::always::chunker::ChunkAccumulator,
    transcriber: &Arc<dyn Transcriber>,
    tail_text: String,
    tail_result: &crate::stt::TranscriptionResult,
    tail_lost: bool,
    total_samples: usize,
    energy: f64,
    speech_end_at: std::time::Instant,
    speculation_used: bool,
) -> Result<RecordResult> {
    // "Transcribing" stays up through grammar and paste — see the note
    // where `record_with_local_vad` takes its transcription result.
    let assembled = chunker.finalize(transcriber);
    let tail = tail_text.trim();
    let mut full_text = assembled.text;
    if !tail.is_empty() {
        // The last chunk ended at our hard-flush cut, not at the speaker's
        // pause: its trailing "..." is a boundary artifact.
        full_text = crate::always::chunker::strip_cut_ellipsis(&full_text).to_string();
        if full_text.is_empty() {
            full_text = tail.to_string();
        } else {
            full_text.push(' ');
            full_text.push_str(tail);
        }
    }
    let unrecovered_parts = assembled.failed_chunks + usize::from(tail_lost);
    if full_text.is_empty() {
        if unrecovered_parts > 0 {
            // Every part was lost: an error, so the user gets the failure
            // cue — never a silent drop of a long dictation.
            return Err(anyhow::anyhow!(
                "{CHUNKS_LOST_ERROR}: {unrecovered_parts} part(s)"
            ));
        }
        return Ok(RecordResult::DroppedNoise { raw: String::new() });
    }
    tracing::info!(
        chunks = assembled.chunk_count,
        failed_chunks = assembled.failed_chunks,
        tail_lost,
        chars = full_text.chars().count(),
        "chunked_utterance_assembled"
    );
    let stt_done_at = std::time::Instant::now();
    // Synthetic result with EMPTY segments, deliberately: the segment-based
    // hallucination heuristics are tuned for short single-request
    // utterances, and the only segment stats available here would describe
    // the tail — letting them judge a multi-minute joined transcript could
    // drop it wholesale.
    // Acoustic confidence for the foreign-speech gate: word-weighted over
    // every chunk plus the tail (unknown if any part is unknown). The live
    // stream / preview signals describe only the open chunk, so they are
    // deliberately not carried here.
    let mut confidence_parts = assembled.confidence_parts;
    let tail_words = tail.split_whitespace().count();
    if tail_words > 0 {
        confidence_parts.push((tail_result.evidence.confidence, tail_words));
    }
    let transcription = crate::stt::TranscriptionResult {
        text: full_text.clone(),
        duration: total_samples as f64 / 16_000.0,
        language: tail_result.language.clone(),
        segments: Vec::new(),
        evidence: crate::stt::RecognitionEvidence {
            confidence: crate::always::chunker::weighted_confidence(&confidence_parts),
            unrecovered_parts,
            ..Default::default()
        },
    };
    Ok(RecordResult::Speech {
        text: full_text,
        energy,
        transcription,
        timing: UtteranceTiming {
            speech_end_at,
            stt_done_at,
            speculation_used,
        },
    })
}

/// Fast energy check for very low thresholds using squared values to avoid sqrt
/// This is much faster for thresholds <= 0.01 where precision isn't critical
#[inline]
fn fast_energy_check(samples: &[i16], threshold_sq: i64) -> bool {
    if samples.is_empty() {
        return false;
    }

    let sum_sq: i64 = samples
        .iter()
        .map(|sample| (*sample as i64) * (*sample as i64))
        .sum();

    // Compare squared values directly (no sqrt needed)
    sum_sq > threshold_sq * samples.len() as i64
}

/// Optimized normalized energy calculation for low thresholds
/// Uses SIMD-friendly operations when possible
fn fast_normalized_energy(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }

    // Use chunks for better cache performance
    let chunk_size = 64; // Process in chunks of 64 for better cache utilization
    let mut sum_sq: i64 = 0;

    for chunk in samples.chunks(chunk_size) {
        for &sample in chunk {
            let sample_i64 = sample as i64;
            sum_sq += sample_i64 * sample_i64;
        }
    }

    (sum_sq as f64 / samples.len() as f64).sqrt() / 32768.0
}

/// Standard normalized energy calculation (for higher thresholds where precision matters)
fn normalized_energy(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: i64 = samples
        .iter()
        .map(|sample| (*sample as i64) * (*sample as i64))
        .sum();
    (sum_sq as f64 / samples.len() as f64).sqrt() / 32768.0
}

pub(crate) fn voice_activity_energy_threshold(cfg: &AlwaysConfig) -> f64 {
    cfg.hear_energy_threshold.max(cfg.energy_threshold)
}

/// Per-frame early-voice gate: both raw energy and Silero probability
/// must clear their (deliberately loose) early thresholds. Pure so the
/// streak behavior is unit-testable with synthetic frame sequences.
fn early_voice_frame_ok(
    frame_energy: f64,
    silero_prob: f32,
    early_voice_energy_threshold: f64,
    speech_threshold: f32,
) -> bool {
    frame_energy >= early_voice_energy_threshold && silero_prob >= speech_threshold * 0.45
}

fn normal_silence_frames(cfg: &AlwaysConfig) -> usize {
    let secs = cfg.silence_secs.clamp(
        NORMAL_SILENCE_FLOOR_SECS,
        crate::always::config::SILENCE_SECS_MAX,
    );
    ((secs * 1000.0) / FRAME_MS as f64).ceil() as usize
}

/// Extended final-silence window used once `looks_mid_sentence` fires:
/// FACTOR × the configured window, capped at +MIDSENTENCE_MAX_EXTRA_SECS.
fn extended_silence_frames(final_silence_frames: usize) -> usize {
    let extra_cap = ((MIDSENTENCE_MAX_EXTRA_SECS * 1000.0) / FRAME_MS as f64).ceil() as usize;
    (((final_silence_frames as f64) * MIDSENTENCE_EXTENSION_FACTOR) as usize)
        .min(final_silence_frames + extra_cap)
}

/// Does the speculative transcript look like an unfinished thought?
///
/// Two signals, both cheap and unit-testable:
/// - no sentence terminator at the end (commas/colons/dashes count as
///   explicitly unfinished), or
/// - a terminator is present but the last word is a connector ("and",
///   "which", …) — Whisper habitually appends a period to incomplete
///   clauses, so the trailing word overrides it.
///
/// False negatives are benign (current behavior: window unchanged).
/// Endpointing now calls [`classify_pause_text`] directly; this boolean
/// view is kept for its truth-table test.
#[cfg(test)]
fn looks_mid_sentence(loc: &crate::always::localization::Localization, text: &str) -> bool {
    classify_pause_text(loc, text) != PauseText::Complete
}

/// What the words before a pause say about whether the speaker is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PauseText {
    /// Ends on a sentence terminator after a complete clause: finish at
    /// the normal (fast) window.
    Complete,
    /// No terminator, but nothing that positively says "more is coming".
    MidSentence,
    /// Positive evidence the speaker is still going: a trailing filler
    /// ("uh", "um", "you know"), a trailing connector ("and", "the",
    /// "to"), a trailing comma/colon/dash, or the recogniser's own
    /// cut-off ellipsis ("all the..."). Held for the hesitation window.
    Hesitating,
}

/// Trailing hesitation fillers. Lowercase, punctuation-stripped. "like"
/// is here because at the END of a stretch of speech it is a filler
/// ("it was, like"), never a sentence ending.
const TRAILING_FILLERS: &[&str] = &[
    "uh", "um", "uhm", "umm", "uhh", "er", "erm", "ah", "hmm", "hm", "mm", "like",
];
/// Two-word trailing fillers.
const TRAILING_FILLER_PAIRS: &[&str] = &["you know", "i mean", "kind of", "sort of"];

fn classify_pause_text(loc: &crate::always::localization::Localization, text: &str) -> PauseText {
    let trimmed = text.trim();
    let Some(last_char) = trimmed.chars().last() else {
        return PauseText::Complete;
    };
    // The recogniser's mark for audio that stopped mid-phrase.
    if trimmed.ends_with("...") || last_char == '…' {
        return PauseText::Hesitating;
    }
    if matches!(last_char, ',' | ';' | ':' | '—' | '-') {
        return PauseText::Hesitating;
    }
    let words: Vec<String> = trimmed
        .split_whitespace()
        .rev()
        .take(2)
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_lowercase()
        })
        .collect();
    let last_word = words.first().map(String::as_str).unwrap_or("");
    if TRAILING_FILLERS.contains(&last_word) || TRAILING_CONNECTORS.contains(&last_word) {
        return PauseText::Hesitating;
    }
    if let [last, prev] = words.as_slice() {
        let pair = format!("{prev} {last}");
        if TRAILING_FILLER_PAIRS.contains(&pair.as_str()) {
            return PauseText::Hesitating;
        }
    }
    if loc.sentence_terminators.contains(&last_char) {
        PauseText::Complete
    } else {
        PauseText::MidSentence
    }
}

/// Live partials carry no reliable punctuation, so only POSITIVE
/// hesitation evidence counts there: a missing terminator in a partial
/// means nothing.
fn partial_says_hesitating(loc: &crate::always::localization::Localization, partial: &str) -> bool {
    classify_pause_text(loc, partial) == PauseText::Hesitating
}

/// Hesitation hold in frames (see `AlwaysConfig::hesitation_silence_secs`).
fn hesitation_silence_frames(cfg: &AlwaysConfig) -> usize {
    ((cfg.hesitation_silence_secs.max(0.0) * 1000.0) / FRAME_MS as f64).ceil() as usize
}

/// End-of-utterance state for the current silence run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PauseVerdict {
    /// Text that decides this pause (speculative STT, or the chunk just
    /// flushed) is still in flight.
    text_pending: bool,
    /// Decided text: `None` = undecided / no text.
    text: Option<PauseText>,
    /// A live partial already ended on a hesitation.
    partial_hesitating: bool,
}

/// Frames of silence after which this pause ends the utterance.
///
/// - Hesitation (decided text or live partial): `max(extended, hesitation)`.
/// - Mid-sentence text: the existing extended window.
/// - Text still in flight: base + decision grace — the paste waits for that
///   same text anyway, so holding the cut costs no paste latency.
/// - Complete (or no text at all): the base window — no added delay.
fn final_silence_cut_frames(
    base_frames: usize,
    normal_frames: usize,
    hesitation_frames: usize,
    v: PauseVerdict,
) -> usize {
    let extended = extended_silence_frames(normal_frames);
    if v.partial_hesitating || v.text == Some(PauseText::Hesitating) {
        return extended.max(hesitation_frames);
    }
    match v.text {
        Some(PauseText::MidSentence) => extended,
        Some(_) => base_frames,
        None if v.text_pending => base_frames + MIDSENTENCE_DECISION_GRACE_FRAMES,
        None => base_frames,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn live_typing_interval_follows_preview_cost() {
        // No pass yet: the fixed cadence.
        assert_eq!(super::live_typing_interval_ms(350, 0), 350);
        // Cheap passes: twice the cost, never under the floor.
        assert_eq!(super::live_typing_interval_ms(350, 100), 200);
        assert_eq!(super::live_typing_interval_ms(350, 40), 150);
        // Costly passes: never slower than the cadence itself.
        assert_eq!(super::live_typing_interval_ms(350, 400), 350);
        // A cadence already under the floor is not slowed down.
        assert_eq!(super::live_typing_interval_ms(100, 30), 100);
    }

    use super::{
        CHUNKED_TAIL_MIN_VOICED_SAMPLES, SHORT_SPEECH_MS, chunk_target_secs,
        chunked_tail_has_voice, early_voice_frame_ok, extended_silence_frames, fast_energy_check,
        fast_normalized_energy, is_short_utterance_so_far, looks_mid_sentence,
        normal_silence_frames, normalized_energy, speaker_gate_allows_score,
        speaker_gate_allows_stt, speaker_gate_allows_transcription,
        speaker_gate_dependencies_ready, voice_activity_energy_threshold,
    };
    use crate::always::AlwaysConfig;

    static CHUNK_TARGET_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Spilled tail WAVs in the test recovery dir whose name carries `label`.
    #[cfg(target_os = "macos")]
    fn spilled_tails(label: &str) -> Vec<std::path::PathBuf> {
        let dir = std::env::temp_dir().join("always-test-failed-chunks");
        std::fs::read_dir(dir)
            .map(|d| {
                d.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.to_string_lossy().ends_with(&format!("-{label}.wav")))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Last-chunk STT failure: the fallback's words become the tail, and
    /// the tail audio is saved for recovery either way.
    #[cfg(target_os = "macos")]
    #[test]
    fn failed_chunked_tail_uses_fallback_text_and_saves_audio() {
        let tail: Vec<i16> = (0..16_000)
            .map(|i| ((i as f32 * 0.05).sin() * 3000.0) as i16)
            .collect();
        let err = anyhow::anyhow!("Apple STT failed: speech recognition timed out");
        let before = spilled_tails("41-tail").len();
        let mut fed = 0;
        let text = super::recover_failed_chunked_tail(&tail, &err, 40, |span| {
            fed = span.len();
            Some("  I mean, actually. ".into())
        });
        assert_eq!(text.as_deref(), Some("I mean, actually."));
        assert_eq!(fed, tail.len(), "the fallback gets the whole failed span");
        let saved = spilled_tails("41-tail");
        assert_eq!(saved.len(), before + 1, "tail audio saved");
        let newest = saved
            .iter()
            .max_by_key(|p| std::fs::metadata(p).unwrap().modified().unwrap())
            .unwrap();
        assert_eq!(
            std::fs::metadata(newest).unwrap().len(),
            44 + 2 * tail.len() as u64
        );
    }

    /// Engine scripted per call: `Ok(text)` or `Err(message)` (the exact
    /// error each local backend raises). Repeats the last entry.
    #[cfg(target_os = "macos")]
    struct ScriptedEngine {
        calls: std::sync::atomic::AtomicUsize,
        script: Vec<Result<&'static str, &'static str>>,
    }

    #[cfg(target_os = "macos")]
    impl crate::stt::Transcriber for ScriptedEngine {
        fn transcribe_from_bytes(
            &self,
            _audio: Vec<u8>,
        ) -> Result<crate::stt::TranscriptionResult, crate::stt::SttError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.script[call.min(self.script.len() - 1)] {
                Ok(text) => Ok(crate::stt::TranscriptionResult {
                    text: text.into(),
                    ..Default::default()
                }),
                Err(msg) => Err(crate::stt::SttError::Other(anyhow::anyhow!(msg))),
            }
        }

        fn transcribe_streaming(
            &self,
            audio: Vec<u8>,
        ) -> std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = Result<
                            crate::stt::StreamingTranscriptionResult,
                            crate::stt::SttError,
                        >,
                    > + Send,
            >,
        > {
            let r = self.transcribe_from_bytes(audio).map(|r| {
                crate::stt::StreamingTranscriptionResult {
                    text: r.text,
                    is_final: true,
                    is_interim: false,
                }
            });
            Box::pin(futures::stream::once(async move { r }))
        }
    }

    /// The error text each pasting backend raises when a call fails:
    /// Apple On-Device (SpeechTranscriber timeout), Parakeet V3 (local
    /// engine) and Groq (retries exhausted — where Livio hit #126). All
    /// reach the chunk / tail recovery the same way.
    #[cfg(target_os = "macos")]
    const BACKEND_FAILURES: [(&str, &str); 3] = [
        ("apple", "Apple STT failed: speech recognition timed out"),
        ("parakeet_v3", "parakeet transcribe failed: inference error"),
        ("groq", "Groq rate-limited the request after 3 attempts"),
    ];

    #[cfg(target_os = "macos")]
    fn engine(
        script: Vec<Result<&'static str, &'static str>>,
    ) -> std::sync::Arc<dyn crate::stt::Transcriber> {
        std::sync::Arc::new(ScriptedEngine {
            calls: Default::default(),
            script,
        })
    }

    /// 2026-10-16 user report (long sentence): `[audio saved: chunk 2]` was
    /// pasted into his message. Chunk 2 fails twice (background + retry)
    /// and the tail is lost too: the paste holds only the words heard, no
    /// marker, and the result says two parts are missing (→ no Return,
    /// overlay cue). Both backends.
    #[cfg(target_os = "macos")]
    #[test]
    fn lost_chunk_and_tail_never_paste_a_marker_on_either_backend() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (backend, failure) in BACKEND_FAILURES {
            // Calls: 0 chunk 1, 1 chunk 2 (fails), 2 chunk 2 retry (fails).
            let t = engine(vec![Ok("Bonjour, voici la première partie"), Err(failure)]);
            let mut chunker = crate::always::chunker::ChunkAccumulator::new();
            chunker.flush(vec![0i16; 16_000], &t, None, rt.handle());
            std::thread::sleep(std::time::Duration::from_millis(50));
            chunker.flush(vec![0i16; 16_000], &t, None, rt.handle());
            std::thread::sleep(std::time::Duration::from_millis(50));
            let r = super::finalize_chunked(
                &chunker,
                &t,
                String::new(),
                &crate::stt::TranscriptionResult::default(),
                true,
                48_000,
                0.05,
                std::time::Instant::now(),
                false,
            )
            .unwrap();
            match r {
                super::RecordResult::Speech {
                    text,
                    transcription,
                    ..
                } => {
                    assert_eq!(text, "Bonjour, voici la première partie", "{backend}");
                    assert!(!text.contains('['), "{backend}: {text:?}");
                    assert_eq!(transcription.evidence.unrecovered_parts, 2, "{backend}");
                }
                _ => panic!("{backend}: heard words were not pasted"),
            }
        }
    }

    /// Nothing at all could be transcribed: an error (→ failure cue), never
    /// a silent drop and never marker text. Both backends.
    #[cfg(target_os = "macos")]
    #[test]
    fn every_part_lost_is_an_error_on_either_backend() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        for (backend, failure) in BACKEND_FAILURES {
            let t = engine(vec![Err(failure)]);
            let mut chunker = crate::always::chunker::ChunkAccumulator::new();
            chunker.flush(vec![0i16; 16_000], &t, None, rt.handle());
            let r = super::finalize_chunked(
                &chunker,
                &t,
                String::new(),
                &crate::stt::TranscriptionResult::default(),
                true,
                32_000,
                0.05,
                std::time::Instant::now(),
                false,
            );
            let err = r.err().unwrap_or_else(|| panic!("{backend}: not an error"));
            assert!(
                format!("{err:#}").contains(super::CHUNKS_LOST_ERROR),
                "{backend}: {err:#}"
            );
        }
    }

    /// A failed tail with no Parakeet rescue (non-English Apple, or the
    /// Parakeet V3 backend itself) gets one fresh call to the pasting
    /// engine, and its words are kept. Both backends.
    #[cfg(target_os = "macos")]
    #[test]
    fn failed_tail_is_recovered_by_a_fresh_call_on_either_backend() {
        let tail = vec![700i16; 8_000];
        for (backend, failure) in BACKEND_FAILURES {
            let t = engine(vec![Ok("et voilà la fin")]);
            let err = anyhow::anyhow!(failure);
            let text = super::recover_failed_chunked_tail(&tail, &err, 1, |span| {
                None.or_else(|| super::retry_tail_once(&t, span))
            });
            assert_eq!(text.as_deref(), Some("et voilà la fin"), "{backend}");
            let t = engine(vec![Err(failure)]);
            let text = super::recover_failed_chunked_tail(&tail, &err, 1, |span| {
                super::retry_tail_once(&t, span)
            });
            assert_eq!(text, None, "{backend}: a lost tail is left out");
        }
    }

    /// No fallback text (helper absent, cold, timed out, or heard nothing):
    /// the tail is left out — never a marker string, which would be pasted
    /// (2026-10-16 user report: `[audio saved: chunk 2]` in his message).
    #[cfg(target_os = "macos")]
    #[test]
    fn failed_chunked_tail_without_fallback_is_left_out_not_a_marker() {
        let tail = vec![500i16; 8_000];
        let err = anyhow::anyhow!("speech recognition timed out");
        assert_eq!(
            super::recover_failed_chunked_tail(&tail, &err, 52, |_| None),
            None
        );
        assert_eq!(
            super::recover_failed_chunked_tail(&tail, &err, 52, |_| Some("  ".into())),
            None
        );
        assert!(spilled_tails("53-tail").len() >= 2);
    }

    /// 2026-10-14 14:51:09Z: after the last chunk flush the user said
    /// "Disappoint me when I get back." (~2 s, quiet mic) and stopped; the
    /// open buffer was that speech plus the final-silence window. Its RMS
    /// fell under the 0.012 gate, so the tail was discarded as silence
    /// and the paste ended "…Um, uh, don't." The VAD had voiced frames.
    #[test]
    fn quiet_chunked_tail_with_vad_speech_is_kept() {
        let threshold = 0.012;
        let voiced = 2 * 16_000;
        let mut tail: Vec<i16> = (0..voiced)
            .map(|i| ((i as f32 * 0.07).sin() * 700.0) as i16)
            .collect();
        tail.extend(std::iter::repeat_n(0i16, 33_600)); // 2.1 s final silence
        let energy = normalized_energy(&tail);
        assert!(
            energy < threshold,
            "fixture must be under the old gate: {energy}"
        );
        // Old rule (energy only) dropped it; the new one keeps it.
        assert!(chunked_tail_has_voice(energy, threshold, voiced));
    }

    #[test]
    fn silent_chunked_tail_is_still_skipped() {
        // Pause-flushed chunk followed by pure trailing silence: no voiced
        // frames, no energy — nothing to transcribe.
        assert!(!chunked_tail_has_voice(0.001, 0.012, 0));
        // An isolated noise frame or two is not a word.
        assert!(!chunked_tail_has_voice(0.001, 0.012, 960));
        assert!(!chunked_tail_has_voice(
            0.001,
            0.012,
            CHUNKED_TAIL_MIN_VOICED_SAMPLES - 1
        ));
        // Loud tails keep the old behaviour.
        assert!(chunked_tail_has_voice(0.02, 0.012, 0));
    }

    #[test]
    fn normalized_energy_handles_empty_input() {
        assert_eq!(normalized_energy(&[]), 0.0);
        assert_eq!(fast_normalized_energy(&[]), 0.0);
    }

    #[test]
    fn normalized_energy_scales_to_i16_range() {
        let samples = [16_384, -16_384];
        let energy = normalized_energy(&samples);
        let fast_energy = fast_normalized_energy(&samples);
        assert!((energy - 0.5).abs() < 0.001);
        assert!((fast_energy - energy).abs() < 0.001); // Fast version should be close
    }

    #[test]
    fn fast_energy_check_works() {
        let samples = [16_384, -16_384, 8_192, -8_192];
        let threshold_sq = (0.01f64 * 32768.0).powi(2) as i64;

        // These samples should easily pass a 0.01 threshold
        assert!(fast_energy_check(&samples, threshold_sq));

        // Very quiet samples should not pass
        let quiet_samples = [10, -10, 5, -5];
        assert!(!fast_energy_check(&quiet_samples, threshold_sq));
    }

    #[test]
    fn fast_methods_are_consistent_with_standard() {
        let test_samples = [
            1000, -800, 1200, -900, 600, -700, 1500, -1100, 400, -300, 800, -600, 200, -100, 900,
            -750,
        ];

        let standard_energy = normalized_energy(&test_samples);
        let fast_energy = fast_normalized_energy(&test_samples);

        // Fast method should be very close to standard method
        assert!((fast_energy - standard_energy).abs() < 0.001);
    }

    #[test]
    fn voice_activity_confirmation_uses_stricter_energy_floor() {
        let cfg = AlwaysConfig {
            energy_threshold: 0.012,
            hear_energy_threshold: 0.001,
            ..Default::default()
        };
        assert_eq!(voice_activity_energy_threshold(&cfg), 0.012);

        let cfg = AlwaysConfig {
            energy_threshold: 0.012,
            hear_energy_threshold: 0.02,
            ..Default::default()
        };
        assert_eq!(voice_activity_energy_threshold(&cfg), 0.02);
    }

    #[test]
    fn normal_silence_window_honors_configured_value() {
        // 0.6s default → 20 frames; the old internal 0.5s cap would
        // have produced 17 and silently shortened every utterance tail.
        let cfg = AlwaysConfig {
            silence_secs: 0.6,
            ..Default::default()
        };
        assert_eq!(normal_silence_frames(&cfg), 20);

        // User-raised window passes through (0.8s → 27 frames).
        let cfg = AlwaysConfig {
            silence_secs: 0.8,
            ..Default::default()
        };
        assert_eq!(normal_silence_frames(&cfg), 27);

        // 2.0s → 67 frames, no cap.
        let cfg = AlwaysConfig {
            silence_secs: 2.0,
            ..Default::default()
        };
        assert_eq!(normal_silence_frames(&cfg), 67);

        // Hard floor still protects against degenerate configs.
        let cfg = AlwaysConfig {
            silence_secs: 0.1,
            ..Default::default()
        };
        assert_eq!(normal_silence_frames(&cfg), 10);
    }

    #[test]
    fn short_window_is_judged_on_the_whole_utterance() {
        // 7 s already committed to a chunk, one 30 ms frame live: this is
        // a long utterance mid-pause, not a new short one.
        assert!(!is_short_utterance_so_far(7 * 16_000, 480));
        // A genuinely short utterance: 300 ms, nothing committed.
        assert!(is_short_utterance_so_far(0, 300 * 16));
        // Boundary: exactly SHORT_SPEECH_MS is no longer short.
        assert!(!is_short_utterance_so_far(0, SHORT_SPEECH_MS as usize * 16));
    }

    #[test]
    fn extended_silence_doubles_but_caps() {
        // 0.9s default → 30 frames → doubled to 60 (1.8s), under the
        // +1.5s (50 frame) cap... 30+50=80 > 60, so factor wins.
        assert_eq!(extended_silence_frames(30), 60);
        // Large user window (3s → 100 frames): cap wins, 100+50=150 < 200.
        assert_eq!(extended_silence_frames(100), 150);
    }

    #[test]
    fn chunk_target_defaults_to_liveish_chunks() {
        let _guard = CHUNK_TARGET_ENV_LOCK
            .lock()
            .expect("CHUNK_TARGET_ENV_LOCK poisoned");
        unsafe { std::env::remove_var("ALWAYS_CHUNK_TARGET_SECS") };

        assert_eq!(chunk_target_secs(), 6);
    }

    #[test]
    fn chunk_target_env_override_is_floored() {
        let _guard = CHUNK_TARGET_ENV_LOCK
            .lock()
            .expect("CHUNK_TARGET_ENV_LOCK poisoned");
        unsafe { std::env::set_var("ALWAYS_CHUNK_TARGET_SECS", "1") };

        assert_eq!(chunk_target_secs(), 3);

        unsafe { std::env::remove_var("ALWAYS_CHUNK_TARGET_SECS") };
    }

    #[test]
    fn looks_mid_sentence_truth_table() {
        let loc = &crate::always::localization::Localization::ENGLISH;
        // No terminator → mid-sentence.
        assert!(looks_mid_sentence(loc, "I went to the store"));
        // Explicit continuation punctuation.
        assert!(looks_mid_sentence(loc, "first item,"));
        assert!(looks_mid_sentence(loc, "the following:"));
        // Whisper's habitual period after a trailing connector.
        assert!(looks_mid_sentence(loc, "I want to change the file and."));
        assert!(looks_mid_sentence(loc, "It depends on the."));
        // Genuinely complete sentences.
        assert!(!looks_mid_sentence(loc, "Send the email now."));
        assert!(!looks_mid_sentence(loc, "Is that correct?"));
        assert!(!looks_mid_sentence(loc, "Stop!"));
        // Degenerate inputs.
        assert!(!looks_mid_sentence(loc, ""));
        assert!(!looks_mid_sentence(loc, "   "));
    }

    /// Mirror of the in-loop streak logic so synthetic frame sequences
    /// can prove transient rejection without a live audio pipeline.
    fn announce_after(frames: &[(f64, f32)]) -> bool {
        let early_energy_threshold = 0.0072; // 0.60 × 0.012 default
        let speech_threshold = 0.5f32;
        let mut streak = 0usize;
        for &(energy, prob) in frames {
            if early_voice_frame_ok(energy, prob, early_energy_threshold, speech_threshold) {
                streak += 1;
            } else {
                streak = 0;
            }
            if streak >= super::EARLY_VOICE_MIN_FRAMES {
                return true;
            }
        }
        false
    }

    #[test]
    fn early_voice_gate_requires_both_signals() {
        // Energy alone (keyboard clack): Silero stays low → no.
        assert!(!early_voice_frame_ok(0.05, 0.10, 0.0072, 0.5));
        // Silero alone (distant TV murmur under the energy floor) → no.
        assert!(!early_voice_frame_ok(0.001, 0.60, 0.0072, 0.5));
        // Both → yes.
        assert!(early_voice_frame_ok(0.02, 0.40, 0.0072, 0.5));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scoring_uses_the_closest_enrolled_style_not_just_the_blend() {
        use super::best_voiceprint_match;
        use crate::always::speaker_embed::combine_embeddings;
        use crate::always::voiceprint::VoiceProfile;
        use std::collections::BTreeMap;

        // Two deliberately different styles, as enrollment produces.
        // Already unit-length, so they stand in for real embeddings.
        let normal = vec![1.0f32, 0.0, 0.0];
        let louder = vec![0.0f32, 1.0, 0.0];
        let combined = combine_embeddings(&[normal.clone(), louder.clone()]).unwrap();

        let mut steps = BTreeMap::new();
        steps.insert("normal".to_string(), normal.clone());
        steps.insert("louder".to_string(), louder.clone());
        let profile = VoiceProfile {
            version: 1,
            model: "test".to_string(),
            steps,
            voiceprint: combined.clone(),
            created_at: String::new(),
            updated_at: String::new(),
        };

        // Speaking in exactly one enrolled style: against the blend this
        // caps at ~0.707, which is the delay-causing ceiling. Against the
        // matching style it is a perfect 1.0.
        let blend_only = crate::always::speaker_embed::cosine(&normal, &combined);
        assert!(
            blend_only < 0.75,
            "blend should visibly penalise a single style, got {blend_only}"
        );
        let (best, matched) = best_voiceprint_match(&normal, &profile);
        assert!(best > 0.99, "matching style should score ~1.0, got {best}");
        assert_eq!(matched, "normal");
        assert!(best > blend_only);

        // Never worse than the old centroid-only behaviour.
        let midway = vec![
            std::f32::consts::FRAC_1_SQRT_2,
            std::f32::consts::FRAC_1_SQRT_2,
            0.0,
        ];
        let (best_mid, _) = best_voiceprint_match(&midway, &profile);
        assert!(best_mid >= crate::always::speaker_embed::cosine(&midway, &combined) - 1e-6);

        // An unrelated voice stays far away — the max does not smuggle
        // impostors past the threshold.
        let impostor = vec![0.0f32, 0.0, 1.0];
        let (best_impostor, _) = best_voiceprint_match(&impostor, &profile);
        assert!(
            best_impostor < 0.1,
            "impostor must stay low, got {best_impostor}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mic_conflict_keeps_the_words_but_suppresses_the_paste() {
        use super::{RecordResult, UtteranceTiming, apply_mic_conflict_preemption};

        let speech = || RecordResult::Speech {
            text: "half a sentence".to_string(),
            energy: 0.05,
            transcription: crate::stt::TranscriptionResult::default(),
            timing: UtteranceTiming {
                speech_end_at: std::time::Instant::now(),
                stt_done_at: std::time::Instant::now(),
                speculation_used: false,
            },
        };

        // No conflict: the utterance stays on the paste path untouched.
        assert!(matches!(
            apply_mic_conflict_preemption(speech(), false),
            RecordResult::Speech { .. }
        ));

        // Conflict: same words, but off the paste path.
        match apply_mic_conflict_preemption(speech(), true) {
            RecordResult::PreemptedByMicConflict { text } => {
                assert_eq!(text, "half a sentence", "the words must survive the cut");
            }
            _ => panic!("expected PreemptedByMicConflict"),
        }

        // Nothing was said before the cut — nothing to keep, nothing to
        // suppress; a drop stays a drop.
        assert!(matches!(
            apply_mic_conflict_preemption(RecordResult::Silence, true),
            RecordResult::Silence
        ));
        assert!(matches!(
            apply_mic_conflict_preemption(RecordResult::DroppedSpeaker { score: 0.1 }, true),
            RecordResult::DroppedSpeaker { .. }
        ));
    }

    #[test]
    fn single_frame_transient_does_not_announce() {
        // One loud frame (clap / key press) surrounded by silence.
        assert!(!announce_after(&[
            (0.0001, 0.01),
            (0.05, 0.30), // the transient — passes both gates for 1 frame
            (0.0001, 0.02),
            (0.0001, 0.01),
        ]));
    }

    #[test]
    fn interrupted_streak_resets() {
        // Two qualifying frames separated by a silent frame must not
        // accumulate across the gap.
        assert!(!announce_after(&[
            (0.05, 0.30),
            (0.0001, 0.01),
            (0.05, 0.30),
            (0.0001, 0.01),
        ]));
    }

    #[test]
    fn sustained_speech_onset_announces() {
        assert!(announce_after(&[
            (0.0001, 0.01),
            (0.03, 0.35),
            (0.04, 0.55)
        ]));
    }

    #[test]
    fn speaker_gate_media_bypass_requires_every_dependency() {
        assert!(speaker_gate_dependencies_ready(true, true, true));
        assert!(!speaker_gate_dependencies_ready(false, true, true));
        assert!(!speaker_gate_dependencies_ready(true, false, true));
        assert!(!speaker_gate_dependencies_ready(true, true, false));
    }

    #[test]
    fn speaker_gate_scoring_error_rejects_utterance() {
        assert!(speaker_gate_allows_score(Some(0.75), 0.50));
        assert!(!speaker_gate_allows_score(Some(0.25), 0.50));
        assert!(!speaker_gate_allows_score(None, 0.50));
    }

    #[test]
    fn requested_speaker_gate_without_embedder_rejects_speech() {
        assert!(!speaker_gate_allows_transcription(true, None, 0.50));
        assert!(speaker_gate_allows_transcription(false, None, 0.50));
    }

    #[test]
    fn speaker_gate_enforces_only_me() {
        // Enforcement ON: unverified speech is blocked from STT so a foreign
        // voice (media / other person) never transcribes or pastes.
        assert!(speaker_gate_allows_stt(false, false));
        assert!(speaker_gate_allows_stt(true, true));
        assert!(!speaker_gate_allows_stt(true, false));
    }

    #[test]
    fn speaker_gate_media_extends_reject_budget_not_threshold() {
        use super::{
            SPEAKER_GATE_EARLY_SAMPLES, SPEAKER_GATE_EARLY_SAMPLES_MEDIA, speaker_gate_reject_from,
        };
        assert_eq!(speaker_gate_reject_from(false), SPEAKER_GATE_EARLY_SAMPLES);
        assert_eq!(
            speaker_gate_reject_from(true),
            SPEAKER_GATE_EARLY_SAMPLES_MEDIA
        );
        const { assert!(SPEAKER_GATE_EARLY_SAMPLES_MEDIA > SPEAKER_GATE_EARLY_SAMPLES) };
        // The pass bar itself never moves with media.
        assert!(!speaker_gate_allows_score(Some(0.49), 0.50));
    }

    fn gate_job_with(
        kind: super::GateJobKind,
        len: usize,
        committed: usize,
    ) -> (super::GateJob, std::sync::mpsc::Sender<Option<f32>>) {
        let (tx, rx) = std::sync::mpsc::channel();
        (
            super::GateJob {
                kind,
                rx,
                len_at_submit: len,
                committed_at_submit: committed,
                voiced_at_submit: len,
                audio_started_at: std::time::Instant::now(),
                scored_len: len.min(super::SPEAKER_TAIL_WINDOW_SAMPLES),
                extra: std::sync::Arc::new(std::sync::OnceLock::new()),
            },
            tx,
        )
    }

    #[test]
    fn gate_job_poll_is_non_blocking_until_verdict_lands() {
        let (job, tx) = gate_job_with(super::GateJobKind::Window, 10, 0);
        assert_eq!(job.poll(), None, "in flight must not block or decide");
        tx.send(Some(0.61)).unwrap();
        assert_eq!(job.poll(), Some(Some(0.61)));
    }

    #[test]
    fn gate_job_window_verdict_carries_span_and_cohort() {
        let (job, _tx) = gate_job_with(super::GateJobKind::Window, 40_000, 0);
        assert_eq!(job.cohort(), None, "no worker result yet: no cohort");
        job.extra.set((vec![0.0; 4], Some(0.71))).unwrap();
        let w = job.window_verdict(0.12);
        assert_eq!(
            (w.start, w.end),
            (40_000 - super::SPEAKER_TAIL_WINDOW_SAMPLES, 40_000)
        );
        assert_eq!(w.cohort, Some(0.71));
        assert!(w.is_foreign());
        assert_eq!(job.embedding().map(Vec::len), Some(4));
        assert_eq!(
            super::SPEAKER_TAIL_WINDOW_SAMPLES,
            crate::always::speaker_trim::WINDOW_SAMPLES,
            "the timeline judges exactly the ladder's window"
        );
    }

    #[test]
    fn gate_job_dead_worker_reads_as_unverifiable() {
        let (job, tx) = gate_job_with(super::GateJobKind::Tentative, 10, 0);
        drop(tx);
        assert_eq!(job.poll(), Some(None));
        assert!(
            !speaker_gate_allows_score(None, 0.5),
            "unverifiable never passes"
        );
    }

    #[test]
    fn gate_job_wait_is_bounded() {
        let (job, _tx) = gate_job_with(super::GateJobKind::Decisive, 10, 0);
        let t = std::time::Instant::now();
        assert_eq!(job.wait(std::time::Duration::from_millis(30)), None);
        assert!(t.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn gate_job_verdict_is_stale_after_flush_or_truncation() {
        let (job, _tx) = gate_job_with(super::GateJobKind::Window, 24_000, 0);
        assert!(!job.is_stale(24_000, 0));
        assert!(
            !job.is_stale(30_000, 0),
            "buffer grew: verdict still describes it"
        );
        assert!(job.is_stale(30_000, 96_000), "chunk flushed in between");
        assert!(
            job.is_stale(10_000, 0),
            "buffer truncated below the boundary"
        );
    }

    #[test]
    fn whole_window_caps_decisive_scoring_cost() {
        use super::{SPEAKER_GATE_WHOLE_MAX_SAMPLES, speaker_gate_whole_window};
        let long = vec![1i16; SPEAKER_GATE_WHOLE_MAX_SAMPLES + 5];
        assert_eq!(
            speaker_gate_whole_window(&long).len(),
            SPEAKER_GATE_WHOLE_MAX_SAMPLES
        );
        let short = vec![1i16; 100];
        assert_eq!(speaker_gate_whole_window(&short).len(), 100);
    }

    #[test]
    fn streaming_preview_is_cumulative_and_preserves_chunk_text() {
        let mut accumulated = String::new();
        assert!(!super::append_streaming_preview(&mut accumulated, "  "));
        assert!(super::append_streaming_preview(
            &mut accumulated,
            "Bonjour, ça va ?"
        ));
        assert!(super::append_streaming_preview(
            &mut accumulated,
            "Très bien."
        ));
        assert_eq!(accumulated, "Bonjour, ça va ? Très bien.");
        assert!(!accumulated.contains(", B, o"));
    }

    #[test]
    fn preview_cadence_fast_path_for_consume_mode_and_streaming_engines() {
        // Consume mode keeps the original fast cadence regardless of
        // engine or pref — external consumers (Iris) depend on it.
        for (streaming, pref) in [(false, false), (false, true), (true, false), (true, true)] {
            let cadence = super::preview_cadence(true, streaming, false, false, pref)
                .expect("consume mode always arms the preview");
            assert_eq!(cadence.interval_ms, super::CONSUME_STREAM_INTERVAL_MS);
            assert_eq!(cadence.min_new_samples, 0);
            assert!(!cadence.require_speculation_idle);
            assert!(cadence.flip_overlay);
            assert!(!cadence.prefix_settled_chunks);
        }
        // A REMOTE streaming engine keeps the fast path: its own round-trip
        // latency is what limits the rate. (This used to read "streaming
        // previews are local + free" — that assumption is what let a local
        // streaming engine run previews back-to-back and peg every core.)
        let cadence = super::preview_cadence(false, true, false, false, false)
            .expect("streaming engine always arms the preview");
        assert_eq!(cadence.interval_ms, super::CONSUME_STREAM_INTERVAL_MS);
    }

    #[test]
    fn preview_cadence_slow_cloud_path_gated_on_pref() {
        // Groq (non-streaming) + pref ON → slow, starvation-safe cadence.
        let cadence = super::preview_cadence(false, false, false, false, true)
            .expect("live-preview pref arms the slow cloud cadence");
        assert_eq!(cadence.interval_ms, super::LIVE_PREVIEW_INTERVAL_MS);
        assert_eq!(cadence.min_new_samples, super::LIVE_PREVIEW_MIN_NEW_SAMPLES);
        assert!(cadence.require_speculation_idle);
        assert!(!cadence.flip_overlay);
        assert!(cadence.prefix_settled_chunks);
        // The slow cadence must actually be slow: a full order of
        // magnitude above the local/consume interval, and it must demand
        // real new audio before burning another round trip.
        assert!(cadence.interval_ms >= 1_000);
        assert!(cadence.min_new_samples >= 8_000);

        // Pref OFF (and no consume/streaming) → no live preview at all.
        assert_eq!(
            super::preview_cadence(false, false, false, false, false),
            None
        );
    }

    /// A LOCAL streaming engine (Nemotron) must never get the 200ms cloud
    /// cadence. That cadence explicitly relies on network round-trip latency
    /// to self-limit; a local engine has none, so previews ran back-to-back,
    /// each re-decoding up to 10s of audio on this machine's own cores.
    /// Observed: load average >90 and `rec_coreaudio_overrun` as the
    /// recorder was starved.
    #[test]
    fn preview_cadence_throttles_local_streaming_engine() {
        for consume in [false, true] {
            for pref in [false, true] {
                let cadence = super::preview_cadence(consume, true, true, false, pref)
                    .expect("local streaming engine arms a throttled preview");

                // The three throttles the cloud path gives up.
                assert_eq!(cadence.interval_ms, super::LOCAL_STREAM_INTERVAL_MS);
                assert_eq!(cadence.min_new_samples, super::LOCAL_STREAM_MIN_NEW_SAMPLES);
                assert!(
                    cadence.require_speculation_idle,
                    "a local preview must yield to speculation — they share the engine"
                );

                // The properties that actually bound CPU. Stated as
                // inequalities so tuning the constants can't silently
                // reintroduce the unthrottled behaviour.
                assert!(
                    cadence.interval_ms >= 560,
                    "must not fire faster than one Nemotron chunk period"
                );
                assert!(
                    cadence.interval_ms > super::CONSUME_STREAM_INTERVAL_MS,
                    "must be strictly slower than the network-bound cadence"
                );
                assert!(
                    cadence.min_new_samples > 0,
                    "min_new_samples: 0 re-decodes identical audio on a compute-bound engine"
                );
            }
        }
    }
}

#[cfg(test)]
#[path = "vad_endpoint_replay.rs"]
mod endpoint_replay_tests;

#[cfg(test)]
mod aec_edge_tests {
    use super::gate_audio_straddles_aec_engage as straddles;
    use std::time::{Duration, Instant};

    /// Replays the 2026-10-14 timings (seconds after an arbitrary base):
    /// the narrator false accept, and the user's own verified windows over
    /// the same video, which started long after the engage edge.
    #[test]
    fn verdicts_straddling_a_playback_engage_are_refused() {
        let base = Instant::now();
        let at = |s: f64| base + Duration::from_secs_f64(s);
        // 11:25:14.941 engage; narrator window scored 11:25:16.369 on the
        // trailing 1.5 s (audio from ~14.8): straddles.
        let engaged = Some(at(14.941));
        assert!(straddles(at(16.369 - 1.5 - 0.1), at(16.369), engaged));
        // Whole-utterance score from voice onset 11:25:10.864: straddles.
        assert!(straddles(at(10.864), at(18.2), engaged));
        // User's verified windows over the same video: 11:25:26.874,
        // 11:25:41.374, 11:26:22.871 … all well after the edge.
        for v in [26.874, 41.374, 82.871, 130.772, 217.768] {
            assert!(!straddles(at(v - 1.6), at(v), engaged), "{v}");
        }
        // Engage edge only seen after the verdict landed: not this one.
        assert!(!straddles(at(10.0), at(12.0), Some(at(12.5))));
        // Guard: an edge just before the window start still counts
        // (capture latency), one well before does not.
        assert!(straddles(at(15.3), at(16.8), engaged));
        assert!(!straddles(at(15.6), at(17.1), engaged));
        // No playback edge ever: never refused.
        assert!(!straddles(at(0.0), at(5.0), None));
    }
}
